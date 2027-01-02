//! Official WebDAV `StorageProvider` plugin (TDD v2.5 §7.4.3).
//!
//! - Uses HTTPS base URL + collection root with Basic or Bearer auth
//! - Proper `PROPFIND Depth: 1` XML parsing and path percent-encoding
//! - Strict HTTP 206 `Content-Range` check (rejects HTTP 200 full-body response as partial slice)
//! - Weak ETag detection (weak ETags NEVER authorize GC deletes)
//! - No atomic directory MOVE or generic server-side resumable upload assumptions.

use base64::Engine;
use pfs_model::{
    new_uuid, now_ms, redact_log_text, sha256_hex, ErrorCode, EvidenceKind, PfsError, PfsResult,
    PLUGIN_API_VERSION,
};
use pfs_storage_contract::{
    is_weak_etag, CapabilityReport, CapabilityStatus, ConfirmedPart, CreatePolicy,
    DeclaredCapabilities, DeleteOutcome, DeletePrecondition, DeleteStatusEvidence, DeviceBinding,
    ListPage, ObjectInfo, PluginDescriptor, ProviderEvidence, QuotaInfo, RangeReadResult,
    StorageProvider, StorageTarget, UploadProgress, UploadSessionRef, WriteEvidence,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::Read;
use std::time::Duration;
use url::Url;

pub const PLUGIN_ID: &str = "webdav";
pub const PLUGIN_VERSION: &str = "0.1.0";

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        plugin_id: PLUGIN_ID.into(),
        plugin_version: PLUGIN_VERSION.into(),
        plugin_api: PLUGIN_API_VERSION,
        config_schema: 1,
        display_name: "WebDAV HTTPS Storage".into(),
        supported_platforms: vec!["linux".into(), "macos".into(), "windows".into(), "android".into()],
        declared: DeclaredCapabilities {
            read: true,
            write_new: true,
            conditional_create: true,
            range_read: true,
            multipart_upload: false,
            list_parts: false,
            exact_version_delete: true,
            delete_termination_proof: false,
            server_checksum: false,
            quota: false,
        },
    }
}

#[derive(Debug, Clone)]
pub struct WebDavConfig {
    pub base_url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub bearer_token: Option<String>,
}

pub struct WebDavStorageProvider {
    device_id: String,
    instance_id: String,
    root_identity: String,
    config_rev: i64,
    read_only: bool,
    allow_delete: bool,
    cfg: WebDavConfig,
    agent: ureq::Agent,
}

fn validate_webdav_url(raw: &str) -> PfsResult<()> {
    let parsed = Url::parse(raw).map_err(|_| PfsError::invalid("invalid WebDAV base_url"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let is_loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
            if is_loopback {
                Ok(())
            } else {
                Err(PfsError::new(
                    ErrorCode::PermissionRequired,
                    "WebDAV requires HTTPS for non-loopback endpoints",
                    "Configure an https:// base_url with valid TLS certificate.",
                ))
            }
        }
        _ => Err(PfsError::invalid("WebDAV base_url must use https://")),
    }
}

impl WebDavStorageProvider {
    pub fn from_binding(binding: &DeviceBinding) -> PfsResult<Self> {
        let base_url = binding
            .params
            .get("base_url")
            .cloned()
            .ok_or_else(|| PfsError::invalid("webdav plugin requires 'base_url'"))?;
        validate_webdav_url(&base_url)?;

        let username = binding.params.get("username").cloned();
        let (password, bearer_token) = if let Some(secret) = &binding.credential_secret {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(secret) {
                (
                    json.get("password").and_then(|v| v.as_str()).map(str::to_string),
                    json.get("bearer_token").and_then(|v| v.as_str()).map(str::to_string),
                )
            } else if username.is_some() {
                (Some(secret.clone()), None)
            } else {
                (None, Some(secret.clone()))
            }
        } else {
            (None, None)
        };

        let cfg = WebDavConfig {
            base_url,
            username,
            password,
            bearer_token,
        };
        Ok(Self::new(
            binding.device_id.clone(),
            binding.instance_id.clone(),
            binding.root_identity.clone(),
            binding.config_rev,
            binding.read_only,
            binding.allow_delete,
            cfg,
        ))
    }

    pub fn new(
        device_id: String,
        instance_id: String,
        root_identity: String,
        config_rev: i64,
        read_only: bool,
        allow_delete: bool,
        cfg: WebDavConfig,
    ) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build();
        Self {
            device_id,
            instance_id,
            root_identity,
            config_rev,
            read_only,
            allow_delete,
            cfg,
            agent,
        }
    }

    fn auth_header(&self) -> Option<String> {
        if let Some(tok) = &self.cfg.bearer_token {
            return Some(format!("Bearer {}", tok));
        }
        if let (Some(u), Some(p)) = (&self.cfg.username, &self.cfg.password) {
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", u, p));
            return Some(format!("Basic {}", encoded));
        }
        None
    }

    fn build_url(&self, locator: &str) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        let encoded: Vec<String> = locator
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(encode_segment)
            .collect();
        if encoded.is_empty() {
            format!("{}/", base)
        } else {
            format!("{}/{}", base, encoded.join("/"))
        }
    }

    fn request(&self, method: &str, locator: &str) -> ureq::Request {
        let mut req = self.agent.request(method, &self.build_url(locator));
        if let Some(auth) = self.auth_header() {
            req = req.set("Authorization", &auth);
        }
        req
    }

    /// Create missing parent collections with `MKCOL` (RFC 4918 §9.7.1; required by Apache `mod_dav`).
    fn ensure_parent_collections(&self, locator: &str) -> PfsResult<()> {
        let parts: Vec<&str> = locator
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() <= 1 {
            return Ok(());
        }
        let mut prefix = String::new();
        for seg in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            let col_url = format!("{}/", self.build_url(&prefix).trim_end_matches('/'));
            let mut req = self.agent.request("MKCOL", &col_url);
            if let Some(auth) = self.auth_header() {
                req = req.set("Authorization", &auth);
            }
            match req.call() {
                Ok(_) => {}
                // 405 Method Not Allowed and 301/302 indicate the collection already exists.
                Err(ureq::Error::Status(405 | 301 | 302, _)) => {}
                Err(e) => return Err(map_dav_err(e)),
            }
        }
        Ok(())
    }
}

fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn verify_content_range(
    header: Option<&str>,
    requested_offset: u64,
    requested_end_inclusive: u64,
    received_len: usize,
) -> (bool, Option<u64>) {
    let Some(raw) = header else {
        return (false, None);
    };
    let Some(rest) = raw.trim().strip_prefix("bytes ") else {
        return (false, None);
    };
    let mut parts = rest.splitn(2, '/');
    let (Some(range_part), Some(total_part)) = (parts.next(), parts.next()) else {
        return (false, None);
    };
    let total = if total_part == "*" {
        None
    } else {
        match total_part.parse::<u64>() {
            Ok(t) => Some(t),
            Err(_) => return (false, None),
        }
    };
    let mut se = range_part.splitn(2, '-');
    let (Some(start_s), Some(end_s)) = (se.next(), se.next()) else {
        return (false, total);
    };
    let (Ok(start), Ok(end)) = (start_s.parse::<u64>(), end_s.parse::<u64>()) else {
        return (false, total);
    };
    if end < start || start != requested_offset || end > requested_end_inclusive {
        return (false, total);
    }
    let expected_slice_len = match end.checked_sub(start).and_then(|d| d.checked_add(1)) {
        Some(v) => v,
        None => return (false, total),
    };
    if (received_len as u64) != expected_slice_len {
        return (false, total);
    }
    if let Some(t) = total {
        if end >= t {
            return (false, total);
        }
    }
    (true, total)
}

fn map_dav_err(err: ureq::Error) -> PfsError {
    match err {
        ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => PfsError::new(
            ErrorCode::PermissionRequired,
            "WebDAV authorization rejected",
            "Re-enter WebDAV credentials in secure storage.",
        ),
        ureq::Error::Status(404, _) => PfsError::not_found("WebDAV resource not found"),
        ureq::Error::Status(409, _) | ureq::Error::Status(412, _) => PfsError::rev_conflict("WebDAV precondition conflict"),
        ureq::Error::Status(429, _) | ureq::Error::Status(503, _) => PfsError::new(
            ErrorCode::RetryLater,
            "WebDAV server busy or rate limited",
            "Retry later with backoff.",
        ),
        ureq::Error::Status(code, _) => PfsError::new(
            ErrorCode::StorageError,
            format!("WebDAV HTTP {}", code),
            "Inspect WebDAV server logs.",
        ),
        ureq::Error::Transport(_) => PfsError::new(
            ErrorCode::RetryLater,
            "WebDAV transport failure (outcome may be unknown)",
            "Reconcile remote resource before retrying.",
        ),
    }
}

fn is_2xx_dav_status(status: &str) -> bool {
    let trimmed = status.trim();
    if trimmed.is_empty() {
        return true; // Allow minimal propstat omitting <status>
    }
    trimmed
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .map(|c| (200..300).contains(&c))
        .unwrap_or(false)
}

fn strip_dav_href(raw_href: &str, base_path: &str) -> String {
    let path_only = if raw_href.starts_with("http://") || raw_href.starts_with("https://") {
        Url::parse(raw_href).map(|u| u.path().to_string()).unwrap_or_else(|_| raw_href.to_string())
    } else {
        raw_href.to_string()
    };
    let decoded_href = percent_decode(&path_only);
    let decoded_base = percent_decode(base_path);
    let norm_base = decoded_base.trim_end_matches('/');
    let rel = if norm_base.is_empty() {
        decoded_href.trim_start_matches('/')
    } else if let Some(rest) = decoded_href.strip_prefix(&format!("{}/", norm_base)) {
        rest
    } else if decoded_href == norm_base {
        ""
    } else {
        decoded_href.trim_start_matches('/')
    };
    rel.to_string()
}

pub fn parse_propfind_xml(xml: &str, base_path: &str) -> PfsResult<Vec<ObjectInfo>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut in_response = false;
    let mut in_propstat = false;
    let mut cur = String::new();
    let mut href = String::new();
    let mut ps_status = String::new();
    let mut ps_len = String::new();
    let mut ps_etag = String::new();
    let mut ps_is_collection = false;
    let mut final_len = 0u64;
    let mut final_etag: Option<String> = None;
    let mut is_collection = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = raw.rsplit(':').next().unwrap_or(&raw).to_lowercase();
                if local == "response" {
                    in_response = true;
                    href.clear();
                    final_len = 0;
                    final_etag = None;
                    is_collection = false;
                } else if in_response && local == "propstat" {
                    in_propstat = true;
                    ps_status.clear();
                    ps_len.clear();
                    ps_etag.clear();
                    ps_is_collection = false;
                } else if in_response && local == "collection" {
                    if in_propstat {
                        ps_is_collection = true;
                    } else {
                        is_collection = true;
                    }
                } else if in_response && local == "href" && !in_propstat {
                    href.clear();
                } else if in_propstat && local == "status" {
                    ps_status.clear();
                } else if in_propstat && local == "getcontentlength" {
                    ps_len.clear();
                } else if in_propstat && local == "getetag" {
                    ps_etag.clear();
                }
                cur = local;
            }
            Ok(Event::Empty(e)) => {
                let raw = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = raw.rsplit(':').next().unwrap_or(&raw).to_lowercase();
                if in_response && local == "collection" {
                    if in_propstat {
                        ps_is_collection = true;
                    } else {
                        is_collection = true;
                    }
                }
            }
            Ok(Event::Text(t)) if in_response => {
                let val = t.unescape().unwrap_or_default();
                if in_propstat {
                    match cur.as_str() {
                        "status" => ps_status.push_str(&val),
                        "getcontentlength" => ps_len.push_str(&val),
                        "getetag" => ps_etag.push_str(&val),
                        _ => {}
                    }
                } else if cur == "href" {
                    href.push_str(&val);
                }
            }
            Ok(Event::End(e)) => {
                let raw = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = raw.rsplit(':').next().unwrap_or(&raw).to_lowercase();
                if local == "propstat" {
                    in_propstat = false;
                    if is_2xx_dav_status(&ps_status) {
                        if ps_is_collection {
                            is_collection = true;
                        }
                        if !ps_len.is_empty() {
                            final_len = ps_len.parse().unwrap_or(0);
                        }
                        if !ps_etag.is_empty() {
                            final_etag = Some(ps_etag.clone());
                        }
                    }
                } else if local == "response" {
                    in_response = false;
                    if !is_collection && !href.is_empty() {
                        let rel = strip_dav_href(&href, base_path);
                        if !rel.is_empty() {
                            let weak = is_weak_etag(final_etag.as_deref());
                            items.push(ObjectInfo {
                                locator: rel,
                                size_bytes: final_len,
                                version_id: if weak { None } else { final_etag.clone() },
                                etag: final_etag.clone(),
                                is_weak_etag: weak,
                                server_sha256: None,
                                last_modified_ms: None,
                            });
                        }
                    }
                }
                cur.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(PfsError::new(ErrorCode::StorageError, format!("WebDAV XML parse error: {}", e), "Retry PROPFIND.")),
            _ => {}
        }
        buf.clear();
    }
    Ok(items)
}

impl StorageProvider for WebDavStorageProvider {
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
        validate_webdav_url(&self.cfg.base_url)?;
        let now = now_ms();
        let mut warnings = Vec::new();
        let mut test_artifacts = Vec::new();
        self.list_page("", None, 10)?;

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
            let loc = format!(".pfs-probe-{}-{}.bin", safe_scope, new_uuid());
            let target = StorageTarget {
                instance_id: self.instance_id.clone(),
                scope: scope.to_string(),
                locator: loc.clone(),
                expected_version: None,
            };
            let sample = b"pfs-webdav-probe-0123456789";
            let ev = self.upload(&target, sample, CreatePolicy::CreateNewOnly)?;
            match self.upload(&target, b"overwrite", CreatePolicy::CreateNewOnly) {
                Err(e) if e.code == ErrorCode::RevConflict => cond_create = CapabilityStatus::Available,
                Ok(_) => {
                    cond_create = CapabilityStatus::Unsupported;
                    warnings.push("WebDAV server ignored If-None-Match; use immutable unique object IDs".into());
                }
                Err(_) => cond_create = CapabilityStatus::Unverified,
            }
            let got = self.read(&target)?;
            readback = if got == sample { CapabilityStatus::Available } else { CapabilityStatus::Unsupported };
            let rng = self.read_range(&target, 4, 6)?;
            range_read = if rng.is_partial_slice && rng.bytes == b"webdav" {
                CapabilityStatus::Available
            } else {
                warnings.push("WebDAV Range returned non-206 or mismatched slice; fall back to policy-gated full download".into());
                CapabilityStatus::Unsupported
            };
            if self.allow_delete && !ev.is_weak_etag && ev.etag.is_some() {
                let del = self.delete_exact(
                    &target,
                    &DeletePrecondition {
                        expected_version: ev.etag.clone().unwrap(),
                        expected_etag: ev.etag,
                        allow_weak_etag: false,
                    },
                    &format!("probe-del-{}", new_uuid()),
                )?;
                if matches!(del, DeleteOutcome::Completed { .. }) {
                    exact_del = CapabilityStatus::Available;
                } else {
                    test_artifacts.push(loc);
                }
            } else {
                exact_del = if ev.is_weak_etag {
                    warnings.push("WebDAV returned weak ETag; GC disabled".into());
                    CapabilityStatus::Unsupported
                } else {
                    CapabilityStatus::Unauthorized
                };
                test_artifacts.push(loc);
            }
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
            multipart_upload: CapabilityStatus::Unsupported,
            list_parts: CapabilityStatus::Unsupported,
            readback_verify: readback,
            exact_version_delete: exact_del,
            delete_termination_proof: CapabilityStatus::Unsupported,
            quota: CapabilityStatus::Unsupported,
            safe_for_publish,
            safe_for_gc,
            warnings,
            test_artifacts,
        })
    }

    fn stat(&self, target: &StorageTarget) -> PfsResult<Option<ObjectInfo>> {
        match self.request("HEAD", &target.locator).call() {
            Ok(resp) => {
                let size = resp.header("Content-Length").and_then(|s| s.parse().ok()).unwrap_or(0);
                let etag = resp.header("ETag").map(|s| s.to_string());
                let weak = is_weak_etag(etag.as_deref());
                Ok(Some(ObjectInfo {
                    locator: target.locator.clone(),
                    size_bytes: size,
                    version_id: if weak { None } else { etag.clone() },
                    etag,
                    is_weak_etag: weak,
                    server_sha256: None,
                    last_modified_ms: None,
                }))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(e) => Err(map_dav_err(e)),
        }
    }

    /// Note: WebDAV `PROPFIND Depth: 1` returns direct children of `prefix` in a single response.
    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> PfsResult<ListPage> {
        let col_url = format!("{}/", self.build_url(prefix).trim_end_matches('/'));
        let mut req = self.agent.request("PROPFIND", &col_url);
        if let Some(auth) = self.auth_header() {
            req = req.set("Authorization", &auth);
        }
        let resp = req
            .set("Depth", "1")
            .set("Content-Type", "application/xml")
            .send_string(r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getetag/></d:prop></d:propfind>"#)
            .map_err(map_dav_err)?;
        if resp.status() != 207 {
            return Err(PfsError::new(
                ErrorCode::StorageError,
                format!("expected WebDAV 207 Multi-Status, got HTTP {}", resp.status()),
                "Verify endpoint supports WebDAV PROPFIND.",
            ));
        }
        let xml = resp.into_string().map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry PROPFIND."))?;
        let base_path = Url::parse(&self.cfg.base_url)
            .map(|u| u.path().to_string())
            .unwrap_or_default();
        let all = parse_propfind_xml(&xml, &base_path)?;
        let start = cursor.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0).min(all.len());
        let page_lim = limit.max(1);
        let end = (start + page_lim).min(all.len());
        let truncated = end < all.len();
        Ok(ListPage {
            items: all[start..end].to_vec(),
            next_cursor: if truncated { Some(end.to_string()) } else { None },
            truncated,
        })
    }

    fn read(&self, target: &StorageTarget) -> PfsResult<Vec<u8>> {
        let mut req = self.request("GET", &target.locator);
        if let Some(exp) = &target.expected_version {
            if is_weak_etag(Some(exp)) {
                return Err(PfsError::invalid("weak ETag cannot satisfy If-Match read precondition"));
            }
            req = req.set("If-Match", exp);
        }
        let resp = req.call().map_err(map_dav_err)?;
        let mut out = Vec::new();
        resp.into_reader()
            .read_to_end(&mut out)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry GET."))?;
        Ok(out)
    }

    fn read_range(&self, target: &StorageTarget, offset: u64, length: u64) -> PfsResult<RangeReadResult> {
        if length == 0 {
            return Ok(RangeReadResult {
                bytes: Vec::new(),
                is_partial_slice: true,
                total_size: None,
            });
        }
        let end = offset.checked_add(length - 1).ok_or_else(|| PfsError::invalid("range overflow"))?;
        let mut req = self
            .request("GET", &target.locator)
            .set("Range", &format!("bytes={}-{}", offset, end));
        if let Some(exp) = &target.expected_version {
            if !is_weak_etag(Some(exp)) {
                req = req.set("If-Match", exp);
            }
        }
        let resp = req.call().map_err(map_dav_err)?;
        let status = resp.status();
        let content_range = resp.header("Content-Range").map(|s| s.to_string());
        let mut bytes = Vec::new();
        resp.into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry range GET."))?;
        let (is_partial, total_size) = if status == 206 {
            verify_content_range(content_range.as_deref(), offset, end, bytes.len())
        } else {
            (false, Some(bytes.len() as u64))
        };
        Ok(RangeReadResult {
            bytes,
            is_partial_slice: is_partial,
            total_size,
        })
    }

    fn upload(&self, target: &StorageTarget, bytes: &[u8], policy: CreatePolicy) -> PfsResult<WriteEvidence> {
        if self.read_only {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "WebDAV binding is read-only", "Grant write permission."));
        }
        self.ensure_parent_collections(&target.locator)?;
        let mut req = self.request("PUT", &target.locator);
        match policy {
            CreatePolicy::CreateNewOnly => req = req.set("If-None-Match", "*"),
            CreatePolicy::IfMatch => {
                let v = target.expected_version.as_deref().ok_or_else(|| PfsError::invalid("IfMatch requires ETag"))?;
                if is_weak_etag(Some(v)) {
                    return Err(PfsError::invalid("weak ETag cannot satisfy If-Match"));
                }
                req = req.set("If-Match", v);
            }
        }
        let resp = req.send_bytes(bytes).map_err(map_dav_err)?;
        // RFC 4918 servers (notably Apache mod_dav) often omit ETag on PUT 201; fall back to HEAD.
        let mut etag = resp.header("ETag").map(|s| s.to_string());
        if etag.is_none() {
            if let Ok(Some(info)) = self.stat(target) {
                etag = info.etag;
            }
        }
        let weak = is_weak_etag(etag.as_deref());
        // Conservative per §7.4.3: server enforcement is established by probe(), not assumed per PUT.
        Ok(WriteEvidence {
            locator: target.locator.clone(),
            size_bytes: bytes.len() as u64,
            version_id: if weak { None } else { etag.clone() },
            etag,
            is_weak_etag: weak,
            cipher_sha256: Some(sha256_hex(bytes)),
            conditional_enforced: false,
        })
    }

    fn start_upload(&self, _target: &StorageTarget) -> PfsResult<UploadSessionRef> {
        Err(PfsError::new(
            ErrorCode::FeatureDisabled,
            "WebDAV does not provide generic resumable multipart uploads",
            "Re-upload frozen ciphertext to a new immutable locator per §7.4.3.",
        ))
    }

    fn resume_upload(&self, _session: &UploadSessionRef) -> PfsResult<UploadProgress> {
        Err(PfsError::new(ErrorCode::FeatureDisabled, "WebDAV multipart unsupported", "Re-upload frozen ciphertext."))
    }

    fn write_part(&self, _session: &UploadSessionRef, _part_number: u32, _bytes: &[u8]) -> PfsResult<ConfirmedPart> {
        Err(PfsError::new(ErrorCode::FeatureDisabled, "WebDAV multipart unsupported", "Use single PUT."))
    }

    fn finish_upload(&self, _session: &UploadSessionRef, _parts: &[ConfirmedPart]) -> PfsResult<WriteEvidence> {
        Err(PfsError::new(ErrorCode::FeatureDisabled, "WebDAV multipart unsupported", "Use single PUT."))
    }

    fn verify(&self, target: &StorageTarget) -> PfsResult<ProviderEvidence> {
        let info = self
            .stat(target)?
            .ok_or_else(|| PfsError::not_found("WebDAV object missing"))?;
        Ok(ProviderEvidence {
            info,
            raw_request_id: None,
        })
    }

    fn delete_exact(
        &self,
        target: &StorageTarget,
        precondition: &DeletePrecondition,
        request_id: &str,
    ) -> PfsResult<DeleteOutcome> {
        if !self.allow_delete || self.read_only {
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({"reason": "read-only or delete disallowed", "request_id": request_id}).to_string(),
            });
        }
        let etag = precondition.expected_etag.as_deref().unwrap_or(&precondition.expected_version);
        if etag.trim().is_empty() {
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({"reason": "empty ETag precondition rejected", "request_id": request_id}).to_string(),
            });
        }
        if is_weak_etag(Some(etag)) && !precondition.allow_weak_etag {
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({"reason": "weak ETag rejected for exact delete", "request_id": request_id}).to_string(),
            });
        }
        match self.request("DELETE", &target.locator).set("If-Match", etag).call() {
            Ok(resp) if resp.status() == 200 || resp.status() == 204 => Ok(DeleteOutcome::Completed {
                delete_request_id: request_id.to_string(),
                target_version: precondition.expected_version.clone(),
            }),
            Err(ureq::Error::Status(412, _)) => Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({"http_status": 412, "reason": "If-Match precondition failed", "request_id": request_id}).to_string(),
            }),
            Err(e) => Ok(DeleteOutcome::Unknown {
                delete_request_id: Some(request_id.to_string()),
                reason: format!("ambiguous WebDAV DELETE result: {}", redact_log_text(&e.to_string())),
            }),
            Ok(resp) => Ok(DeleteOutcome::Unknown {
                delete_request_id: Some(request_id.to_string()),
                reason: format!("unexpected HTTP status {}", resp.status()),
            }),
        }
    }

    fn delete_status(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        Ok(DeleteStatusEvidence::StillInFlightOrUnknown {
            delete_request_id: request_id.to_string(),
            reason: "WebDAV lacks verifiable async delete termination proof".into(),
        })
    }

    fn cancel_delete(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        Ok(DeleteStatusEvidence::StillInFlightOrUnknown {
            delete_request_id: request_id.to_string(),
            reason: "WebDAV cannot prove cancellation of an in-flight DELETE".into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_propfind_full_url_percent_decoded_and_filters_weak_and_404_propstat() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/dav/pfs/</D:href>
            <D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>https://nas.example.com/dav/pfs/my%20obj1.bin</D:href>
            <D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:getcontentlength>32</D:getcontentlength><D:getetag>"abc123"</D:getetag></D:prop></D:propstat>
            <D:propstat><D:status>HTTP/1.1 404 Not Found</D:status><D:prop><D:getcontentlength>999</D:getcontentlength><D:getetag>"stale"</D:getetag></D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/pfs2/obj2.bin</D:href>
            <D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:getcontentlength>64</D:getcontentlength><D:getetag>W/"weak"</D:getetag></D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;
        let items = parse_propfind_xml(xml, "/dav/pfs").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].locator, "my obj1.bin");
        assert_eq!(items[0].size_bytes, 32);
        assert!(!items[0].is_weak_etag);
        assert_eq!(items[0].version_id.as_deref(), Some("\"abc123\""));
        assert_eq!(items[1].locator, "dav/pfs2/obj2.bin");
        assert!(items[1].is_weak_etag);
        assert!(items[1].version_id.is_none());

        assert!(validate_webdav_url("https://nas.example.com/dav").is_ok());
        assert!(validate_webdav_url("http://127.0.0.1:8080/dav").is_ok());
        assert!(validate_webdav_url("http://nas.example.com/dav").is_err());
        assert_eq!(verify_content_range(Some("bytes 4-9/20"), 4, 9, 6), (true, Some(20)));
        assert_eq!(verify_content_range(Some("bytes 0-9/20"), 4, 9, 10), (false, Some(20)));
    }
}
