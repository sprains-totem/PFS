//! Storage contract conformance test suite + fault-injecting mock adapter
//! supporting S01–S04 and R01c regression tests (TDD v2.5 §7.4, §14.5, Appendix D.2.2–D.2.3).

use pfs_model::{now_ms, sha256_hex, ErrorCode, EvidenceKind, PfsError, PfsResult, PLUGIN_API_VERSION};
use pfs_storage_contract::{
    CapabilityReport, CapabilityStatus, ConfirmedPart, CreatePolicy, DeclaredCapabilities,
    DeleteOutcome, DeletePrecondition, DeleteStatusEvidence, ListPage, ObjectInfo,
    PluginDescriptor, ProviderEvidence, QuotaInfo, RangeReadResult, StorageProvider, StorageTarget,
    UploadProgress, UploadSessionRef, WriteEvidence,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default)]
pub struct FaultInjectionConfig {
    /// If true, Range returns full object body with `is_partial_slice = false` (S03).
    pub range_returns_full_body: bool,
    /// If true, ETag is weak `W/"..."` (S03).
    pub weak_etag: bool,
    /// If true, `CreateNewOnly` ignores precondition and overwrites (S03).
    pub ignore_conditional_create: bool,
    /// If true, `delete_exact` returns `Unknown` (simulates timeout/dropped response) while leaving object readable until `release_late_delete()` is called (R01c)!
    pub timeout_delete_in_flight: bool,
    /// If true, `cancel_delete` can return a verifiable terminal cancellation proof (R01c).
    pub provable_cancel_delete: bool,
    /// If true, `list_page` stops early with `truncated = true`.
    pub truncate_listing: bool,
    /// If true, uploads fail with PermissionRequired (auth revoked, S04).
    pub auth_revoked: bool,
}

#[derive(Clone)]
struct StoredObj {
    bytes: Vec<u8>,
    version: String,
    etag: String,
    weak: bool,
}

#[derive(Default)]
struct MockInner {
    objects: BTreeMap<String, StoredObj>,
    parts: BTreeMap<String, BTreeMap<u32, (Vec<u8>, String)>>,
    in_flight_deletes: BTreeMap<String, (String, String)>, // req_id -> (locator, version)
    delete_states: BTreeMap<String, DeleteStatusEvidence>,
    faults: FaultInjectionConfig,
    seq: u64,
}

/// Thread-safe in-memory StorageProvider with deterministic fault injection.
#[derive(Clone)]
pub struct FaultMockProvider {
    pub instance_id: String,
    pub root_identity: String,
    inner: Arc<Mutex<MockInner>>,
}

impl FaultMockProvider {
    pub fn new(instance_id: impl Into<String>, root_identity: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            root_identity: root_identity.into(),
            inner: Arc::new(Mutex::new(MockInner::default())),
        }
    }

    pub fn set_faults(&self, faults: FaultInjectionConfig) {
        self.inner.lock().unwrap().faults = faults;
    }

    /// Deliver a previously timed-out in-flight DELETE (R01c late delete test).
    pub fn release_late_delete(&self, request_id: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some((loc, ver)) = g.in_flight_deletes.remove(request_id) else {
            return false;
        };
        let removed = if let Some(obj) = g.objects.get(&loc) {
            if obj.version == ver {
                g.objects.remove(&loc);
                true
            } else {
                false
            }
        } else {
            false
        };
        g.delete_states.insert(
            request_id.to_string(),
            DeleteStatusEvidence::Completed {
                delete_request_id: request_id.to_string(),
                observed_at_ms: now_ms(),
            },
        );
        removed
    }

    /// Mutate/corrupt an object directly (for recovery & integrity testing).
    pub fn corrupt_object(&self, locator: &str, new_bytes: Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(obj) = g.objects.get_mut(locator) {
            obj.bytes = new_bytes;
        }
    }

    /// Hard-remove an object (for missing-blob recovery testing).
    pub fn remove_object_raw(&self, locator: &str) {
        self.inner.lock().unwrap().objects.remove(locator);
    }

    /// Check if an object currently exists in storage.
    pub fn has_object(&self, locator: &str) -> bool {
        self.inner.lock().unwrap().objects.contains_key(locator)
    }
}

impl StorageProvider for FaultMockProvider {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            plugin_id: "fault-mock".into(),
            plugin_version: "0.1.0".into(),
            plugin_api: PLUGIN_API_VERSION,
            config_schema: 1,
            display_name: "Fault-Injecting Conformance Mock".into(),
            supported_platforms: vec!["test".into()],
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

    fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn root_identity(&self) -> &str {
        &self.root_identity
    }

    fn capabilities(&self) -> DeclaredCapabilities {
        self.descriptor().declared
    }

    fn probe(&self, scope: &str, allow_write_test: bool) -> PfsResult<CapabilityReport> {
        let g = self.inner.lock().unwrap();
        let now = now_ms();
        let cond = if g.faults.ignore_conditional_create {
            CapabilityStatus::Unsupported
        } else if allow_write_test {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unverified
        };
        let rng = if g.faults.range_returns_full_body {
            CapabilityStatus::Unsupported
        } else {
            CapabilityStatus::Available
        };
        let del = if g.faults.weak_etag {
            CapabilityStatus::Unsupported
        } else {
            CapabilityStatus::Available
        };
        Ok(CapabilityReport {
            device_id: "test-device".into(),
            instance_id: self.instance_id.clone(),
            plugin_id: "fault-mock".into(),
            plugin_version: "0.1.0".into(),
            config_rev: 0,
            observed_at_ms: now,
            expires_at_ms: now + 3_600_000,
            range_read: rng,
            conditional_create: cond,
            multipart_upload: CapabilityStatus::Available,
            list_parts: CapabilityStatus::Available,
            readback_verify: if allow_write_test { CapabilityStatus::Available } else { CapabilityStatus::Unverified },
            exact_version_delete: del,
            delete_termination_proof: if g.faults.provable_cancel_delete { CapabilityStatus::Available } else { CapabilityStatus::Unsupported },
            quota: CapabilityStatus::Unsupported,
            safe_for_publish: cond == CapabilityStatus::Available,
            safe_for_gc: del == CapabilityStatus::Available,
            warnings: vec![format!("probed scope={}", scope)],
            test_artifacts: vec![],
        })
    }

    fn stat(&self, target: &StorageTarget) -> PfsResult<Option<ObjectInfo>> {
        let g = self.inner.lock().unwrap();
        Ok(g.objects.get(&target.locator).map(|o| ObjectInfo {
            locator: target.locator.clone(),
            size_bytes: o.bytes.len() as u64,
            version_id: Some(o.version.clone()),
            etag: Some(o.etag.clone()),
            is_weak_etag: o.weak,
            server_sha256: Some(sha256_hex(&o.bytes)),
            last_modified_ms: Some(now_ms()),
        }))
    }

    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> PfsResult<ListPage> {
        let g = self.inner.lock().unwrap();
        let all: Vec<ObjectInfo> = g
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, o)| ObjectInfo {
                locator: k.clone(),
                size_bytes: o.bytes.len() as u64,
                version_id: Some(o.version.clone()),
                etag: Some(o.etag.clone()),
                is_weak_etag: o.weak,
                server_sha256: None,
                last_modified_ms: None,
            })
            .collect();
        let start = cursor.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0).min(all.len());
        let end = (start + limit.max(1)).min(all.len());
        let truncated = g.faults.truncate_listing || end < all.len();
        Ok(ListPage {
            items: all[start..end].to_vec(),
            next_cursor: if end < all.len() { Some(end.to_string()) } else { None },
            truncated,
        })
    }

    fn read(&self, target: &StorageTarget) -> PfsResult<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        if g.faults.auth_revoked {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "auth revoked", "Re-authorize."));
        }
        let o = g.objects.get(&target.locator).ok_or_else(|| PfsError::not_found("object missing"))?;
        if let Some(exp) = &target.expected_version {
            if &o.version != exp {
                return Err(PfsError::rev_conflict("version mismatch"));
            }
        }
        Ok(o.bytes.clone())
    }

    fn read_range(&self, target: &StorageTarget, offset: u64, length: u64) -> PfsResult<RangeReadResult> {
        let g = self.inner.lock().unwrap();
        if g.faults.auth_revoked {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "auth revoked", "Re-authorize."));
        }
        let o = g.objects.get(&target.locator).ok_or_else(|| PfsError::not_found("object missing"))?;
        if let Some(exp) = &target.expected_version {
            if &o.version != exp {
                return Err(PfsError::rev_conflict("version mismatch"));
            }
        }
        if g.faults.range_returns_full_body {
            return Ok(RangeReadResult {
                bytes: o.bytes.clone(),
                is_partial_slice: false,
                total_size: Some(o.bytes.len() as u64),
            });
        }
        let total = o.bytes.len() as u64;
        if length == 0 || offset >= total {
            return Ok(RangeReadResult {
                bytes: Vec::new(),
                is_partial_slice: true,
                total_size: Some(total),
            });
        }
        let take = length.min(total - offset);
        Ok(RangeReadResult {
            bytes: o.bytes[offset as usize..(offset + take) as usize].to_vec(),
            is_partial_slice: true,
            total_size: Some(total),
        })
    }

    fn upload(&self, target: &StorageTarget, bytes: &[u8], policy: CreatePolicy) -> PfsResult<WriteEvidence> {
        let mut g = self.inner.lock().unwrap();
        if g.faults.auth_revoked {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "auth revoked", "Re-authorize."));
        }
        if policy == CreatePolicy::CreateNewOnly
            && !g.faults.ignore_conditional_create
            && g.objects.contains_key(&target.locator)
        {
            return Err(PfsError::rev_conflict("object already exists"));
        }
        g.seq += 1;
        let digest = sha256_hex(bytes);
        let ver = format!("v{}-{}", g.seq, &digest[..8]);
        let weak = g.faults.weak_etag;
        let etag = if weak { format!("W/\"{}\"", digest) } else { format!("\"{}\"", digest) };
        let enforced = !g.faults.ignore_conditional_create;
        g.objects.insert(
            target.locator.clone(),
            StoredObj {
                bytes: bytes.to_vec(),
                version: ver.clone(),
                etag: etag.clone(),
                weak,
            },
        );
        Ok(WriteEvidence {
            locator: target.locator.clone(),
            size_bytes: bytes.len() as u64,
            version_id: Some(ver),
            etag: Some(etag),
            is_weak_etag: weak,
            cipher_sha256: Some(digest),
            conditional_enforced: enforced,
        })
    }

    fn start_upload(&self, target: &StorageTarget) -> PfsResult<UploadSessionRef> {
        let mut g = self.inner.lock().unwrap();
        g.seq += 1;
        let id = format!("mp-{}", g.seq);
        g.parts.insert(id.clone(), BTreeMap::new());
        Ok(UploadSessionRef {
            session_id: id,
            locator: target.locator.clone(),
            instance_id: self.instance_id.clone(),
        })
    }

    fn resume_upload(&self, session: &UploadSessionRef) -> PfsResult<UploadProgress> {
        let g = self.inner.lock().unwrap();
        let map = g.parts.get(&session.session_id).ok_or_else(|| PfsError::not_found("upload session missing"))?;
        let parts: Vec<ConfirmedPart> = map
            .iter()
            .map(|(num, (data, etag))| ConfirmedPart {
                part_number: *num,
                size_bytes: data.len() as u64,
                etag: etag.clone(),
            })
            .collect();
        let mut contiguous = 0u64;
        let mut exp = 1u32;
        for p in &parts {
            if p.part_number == exp {
                contiguous += p.size_bytes;
                exp += 1;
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

    fn write_part(&self, session: &UploadSessionRef, part_number: u32, bytes: &[u8]) -> PfsResult<ConfirmedPart> {
        let mut g = self.inner.lock().unwrap();
        if g.faults.auth_revoked {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "auth revoked", "Re-authorize."));
        }
        let etag = sha256_hex(bytes);
        let map = g.parts.get_mut(&session.session_id).ok_or_else(|| PfsError::not_found("session missing"))?;
        map.insert(part_number, (bytes.to_vec(), etag.clone()));
        Ok(ConfirmedPart {
            part_number,
            size_bytes: bytes.len() as u64,
            etag,
        })
    }

    fn finish_upload(&self, session: &UploadSessionRef, parts: &[ConfirmedPart]) -> PfsResult<WriteEvidence> {
        if parts.is_empty() {
            return Err(PfsError::invalid("cannot finish multipart upload with no parts"));
        }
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
        let mut combined = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            let map = g.parts.remove(&session.session_id).ok_or_else(|| PfsError::not_found("session missing"))?;
            for p in &sorted {
                let (data, etag) = map.get(&p.part_number).ok_or_else(|| PfsError::integrity("missing part"))?;
                if etag != &p.etag {
                    return Err(PfsError::integrity("part etag mismatch"));
                }
                combined.extend_from_slice(data);
            }
        }
        self.upload(
            &StorageTarget {
                instance_id: self.instance_id.clone(),
                scope: "mp".into(),
                locator: session.locator.clone(),
                expected_version: None,
            },
            &combined,
            CreatePolicy::CreateNewOnly,
        )
    }

    fn verify(&self, target: &StorageTarget) -> PfsResult<ProviderEvidence> {
        let info = self
            .stat(target)?
            .ok_or_else(|| PfsError::not_found("object missing"))?;
        Ok(ProviderEvidence {
            info,
            raw_request_id: Some("mock-verify".into()),
        })
    }

    fn delete_exact(
        &self,
        target: &StorageTarget,
        precondition: &DeletePrecondition,
        request_id: &str,
    ) -> PfsResult<DeleteOutcome> {
        let mut g = self.inner.lock().unwrap();
        if g.faults.timeout_delete_in_flight {
            g.in_flight_deletes.insert(
                request_id.to_string(),
                (target.locator.clone(), precondition.expected_version.clone()),
            );
            g.delete_states.insert(
                request_id.to_string(),
                DeleteStatusEvidence::StillInFlightOrUnknown {
                    delete_request_id: request_id.to_string(),
                    reason: "connection timed out; DELETE may still be in flight".into(),
                },
            );
            return Ok(DeleteOutcome::Unknown {
                delete_request_id: Some(request_id.to_string()),
                reason: "network timeout; request may execute late".into(),
            });
        }
        let Some(obj) = g.objects.get(&target.locator) else {
            let proof = serde_json::json!({"reason": "absent", "request_id": request_id}).to_string();
            g.delete_states.insert(
                request_id.to_string(),
                DeleteStatusEvidence::ExecutionFailedNoEffect {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof.clone(),
                    observed_at_ms: now_ms(),
                },
            );
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        };
        if obj.weak && !precondition.allow_weak_etag {
            let proof = serde_json::json!({"reason": "weak ETag rejected", "request_id": request_id}).to_string();
            g.delete_states.insert(
                request_id.to_string(),
                DeleteStatusEvidence::ExecutionFailedNoEffect {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof.clone(),
                    observed_at_ms: now_ms(),
                },
            );
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        }
        if obj.version != precondition.expected_version {
            let proof = serde_json::json!({"reason": "version mismatch", "request_id": request_id}).to_string();
            g.delete_states.insert(
                request_id.to_string(),
                DeleteStatusEvidence::ExecutionFailedNoEffect {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof.clone(),
                    observed_at_ms: now_ms(),
                },
            );
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        }
        if let Some(exp_etag) = &precondition.expected_etag {
            if exp_etag != &obj.etag {
                let proof = serde_json::json!({"reason": "etag mismatch", "request_id": request_id}).to_string();
                g.delete_states.insert(
                    request_id.to_string(),
                    DeleteStatusEvidence::ExecutionFailedNoEffect {
                        delete_request_id: request_id.to_string(),
                        evidence_kind: EvidenceKind::Refused,
                        proof_json: proof.clone(),
                        observed_at_ms: now_ms(),
                    },
                );
                return Ok(DeleteOutcome::Refused {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof,
                });
            }
        }
        g.objects.remove(&target.locator);
        g.delete_states.insert(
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
            .inner
            .lock()
            .unwrap()
            .delete_states
            .get(request_id)
            .cloned()
            .unwrap_or_else(|| DeleteStatusEvidence::StillInFlightOrUnknown {
                delete_request_id: request_id.to_string(),
                reason: "unknown request_id".into(),
            }))
    }

    fn cancel_delete(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        let mut g = self.inner.lock().unwrap();
        if !g.faults.provable_cancel_delete {
            return Ok(DeleteStatusEvidence::StillInFlightOrUnknown {
                delete_request_id: request_id.to_string(),
                reason: "provider accepted cancel but cannot prove termination".into(),
            });
        }
        if g.in_flight_deletes.remove(request_id).is_some() {
            let ev = DeleteStatusEvidence::CancelledTerminal {
                delete_request_id: request_id.to_string(),
                proof_json: serde_json::json!({
                    "request_id": request_id,
                    "cancelled_before_execution": true,
                    "cannot_execute_late": true,
                    "observed_at_ms": now_ms(),
                })
                .to_string(),
                observed_at_ms: now_ms(),
            };
            g.delete_states.insert(request_id.to_string(), ev.clone());
            return Ok(ev);
        }
        Ok(DeleteStatusEvidence::StillInFlightOrUnknown {
            delete_request_id: request_id.to_string(),
            reason: "delete already executed or unknown".into(),
        })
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

fn ensure(cond: bool, msg: impl Into<String>) -> PfsResult<()> {
    if cond {
        Ok(())
    } else {
        Err(PfsError::new(
            ErrorCode::StorageError,
            msg,
            "Fix provider behavior to satisfy StorageProvider contract.",
        ))
    }
}

/// Run the shared storage conformance check (empty object, pagination, CreateNewOnly, range, multipart, readback, exact delete).
pub fn run_basic_conformance(provider: &dyn StorageProvider, scope: &str) -> PfsResult<()> {
    let report = provider.probe(scope, true)?;
    if !report.safe_for_publish {
        return Err(PfsError::new(
            ErrorCode::StorageError,
            "provider failed publish safety probe",
            "Inspect probe warnings before enabling publishing.",
        ));
    }

    // Empty object roundtrip
    let empty_target = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.into(),
        locator: format!("{}/empty.bin", scope),
        expected_version: None,
    };
    let ev_empty = provider.upload(&empty_target, &[], CreatePolicy::CreateNewOnly)?;
    ensure(provider.read(&empty_target)?.is_empty(), "empty object readback mismatch")?;
    ensure(
        provider.upload(&empty_target, b"x", CreatePolicy::CreateNewOnly).is_err(),
        "CreateNewOnly failed to reject overwrite",
    )?;

    // Non-empty + range + pagination
    let data = b"0123456789abcdef-conformance-payload";
    let t1 = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.into(),
        locator: format!("{}/data1.bin", scope),
        expected_version: None,
    };
    let ev1 = provider.upload(&t1, data, CreatePolicy::CreateNewOnly)?;
    let r = provider.read_range(&t1, 10, 6)?;
    ensure(r.is_partial_slice && r.bytes == b"abcdef", "range read mismatch")?;

    let p1 = provider.list_page(scope, None, 1)?;
    ensure(p1.items.len() == 1 && p1.truncated, "list_page pagination mismatch")?;
    let p2 = provider.list_page(scope, p1.next_cursor.as_deref(), 10)?;
    ensure(!p2.items.is_empty(), "list_page second page unexpectedly empty")?;

    // Multipart upload with non-contiguous part check
    if report.multipart_upload == CapabilityStatus::Available {
        let mt = StorageTarget {
            instance_id: provider.instance_id().into(),
            scope: scope.into(),
            locator: format!("{}/mp.bin", scope),
            expected_version: None,
        };
        let sess = provider.start_upload(&mt)?;
        let part3 = provider.write_part(&sess, 3, b"CCC")?;
        let part1 = provider.write_part(&sess, 1, b"AAAA")?;
        let prog = provider.resume_upload(&sess)?;
        // Non-contiguous parts (1 and 3 without 2) must NOT sum as contiguous!
        ensure(
            prog.contiguous_bytes == 4,
            format!("non-contiguous multipart reported {} bytes", prog.contiguous_bytes),
        )?;
        let part2 = provider.write_part(&sess, 2, b"BB")?;
        let prog2 = provider.resume_upload(&sess)?;
        ensure(
            prog2.contiguous_bytes == 9,
            format!("contiguous multipart reported {} bytes", prog2.contiguous_bytes),
        )?;
        let ev_mp = provider.finish_upload(&sess, &[part1, part2, part3])?;
        ensure(provider.read(&mt)? == b"AAAABBCCC", "multipart assembled body mismatch")?;
        if report.safe_for_gc {
            let vid = ev_mp
                .version_id
                .ok_or_else(|| PfsError::integrity("safe_for_gc provider missing version_id"))?;
            let _ = provider.delete_exact(
                &mt,
                &DeletePrecondition {
                    expected_version: vid,
                    expected_etag: ev_mp.etag,
                    allow_weak_etag: false,
                },
                "conf-del-mp",
            )?;
        }
    }

    if report.safe_for_gc {
        let ev_empty_vid = ev_empty
            .version_id
            .ok_or_else(|| PfsError::integrity("safe_for_gc provider missing empty version_id"))?;
        let _ = provider.delete_exact(
            &empty_target,
            &DeletePrecondition {
                expected_version: ev_empty_vid,
                expected_etag: ev_empty.etag,
                allow_weak_etag: false,
            },
            "conf-del-empty",
        )?;
        let ev1_vid = ev1
            .version_id
            .ok_or_else(|| PfsError::integrity("safe_for_gc provider missing object version_id"))?;
        let _ = provider.delete_exact(
            &t1,
            &DeletePrecondition {
                expected_version: ev1_vid,
                expected_etag: ev1.etag,
                allow_weak_etag: false,
            },
            "conf-del-1",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_mock_passes_basic_conformance() {
        let p = FaultMockProvider::new("mock-1", "root-1");
        run_basic_conformance(&p, "conf").unwrap();
    }

    #[test]
    fn s03_degradations_detected() {
        let p = FaultMockProvider::new("mock-deg", "root-deg");
        p.set_faults(FaultInjectionConfig {
            range_returns_full_body: true,
            weak_etag: true,
            ignore_conditional_create: true,
            truncate_listing: true,
            ..Default::default()
        });
        let rep = p.probe("s03", true).unwrap();
        assert!(!rep.safe_for_publish);
        assert!(!rep.safe_for_gc);
        assert_eq!(rep.range_read, CapabilityStatus::Unsupported);
        let t = StorageTarget {
            instance_id: "mock-deg".into(),
            scope: "s03".into(),
            locator: "x".into(),
            expected_version: None,
        };
        let ev = p.upload(&t, b"hello", CreatePolicy::CreateNewOnly).unwrap();
        let rng = p.read_range(&t, 1, 2).unwrap();
        assert!(!rng.is_partial_slice);
        let page = p.list_page("", None, 10).unwrap();
        assert!(page.truncated);
        // Weak ETag delete must be refused
        let del = p
            .delete_exact(
                &t,
                &DeletePrecondition {
                    expected_version: ev.version_id.unwrap(),
                    expected_etag: ev.etag,
                    allow_weak_etag: false,
                },
                "del-weak",
            )
            .unwrap();
        assert!(matches!(del, DeleteOutcome::Refused { .. }));
        assert!(p.has_object("x"));
    }

    #[test]
    fn r01c_timeout_delete_returns_unknown_until_late_delivery() {
        let p = FaultMockProvider::new("mock-r01c", "root-r01c");
        let t = StorageTarget {
            instance_id: "mock-r01c".into(),
            scope: "r01c".into(),
            locator: "obj.bin".into(),
            expected_version: None,
        };
        let ev = p.upload(&t, b"immutable", CreatePolicy::CreateNewOnly).unwrap();
        p.set_faults(FaultInjectionConfig {
            timeout_delete_in_flight: true,
            ..Default::default()
        });
        let out = p
            .delete_exact(
                &t,
                &DeletePrecondition {
                    expected_version: ev.version_id.unwrap(),
                    expected_etag: ev.etag,
                    allow_weak_etag: false,
                },
                "req-late-1",
            )
            .unwrap();
        assert!(matches!(out, DeleteOutcome::Unknown { .. }));
        assert!(p.has_object("obj.bin"));
        assert!(matches!(
            p.cancel_delete("req-late-1").unwrap(),
            DeleteStatusEvidence::StillInFlightOrUnknown { .. }
        ));
        assert!(p.release_late_delete("req-late-1"));
        assert!(!p.has_object("obj.bin"));
    }
}
