//! Official S3-compatible object storage `StorageProvider` plugin (TDD v2.5 §7.4.3).
//!
//! Pure-Rust AWS SigV4 + `ureq` (rustls) + `quick-xml`:
//! - Path-style or virtual-host-style addressing
//! - `ListObjectsV2` pagination (never treats truncated/errored page as empty)
//! - Conditional create (`If-None-Match: *`) probed explicitly
//! - Strict HTTP 206 `Content-Range` check on range reads
//! - Multipart upload (`CreateMultipartUpload`, `UploadPart`, `ListParts`, `CompleteMultipartUpload`)
//! - Exact VersionId deletes; rejects weak ETags; returns `Unknown` on timeout/ambiguous errors.

use chrono::Utc;
use hmac::{Hmac, Mac};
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
use sha2::Sha256;
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;
use url::Url;

pub const PLUGIN_ID: &str = "s3";
pub const PLUGIN_VERSION: &str = "0.1.0";

type HmacSha256 = Hmac<Sha256>;

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        plugin_id: PLUGIN_ID.into(),
        plugin_version: PLUGIN_VERSION.into(),
        plugin_api: PLUGIN_API_VERSION,
        config_schema: 1,
        display_name: "S3-Compatible Object Storage".into(),
        supported_platforms: vec!["linux".into(), "macos".into(), "windows".into(), "android".into()],
        declared: DeclaredCapabilities {
            read: true,
            write_new: true,
            conditional_create: true,
            range_read: true,
            multipart_upload: true,
            list_parts: true,
            exact_version_delete: true,
            delete_termination_proof: false,
            server_checksum: false,
            quota: false,
        },
    }
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub path_style: bool,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

pub struct S3StorageProvider {
    device_id: String,
    instance_id: String,
    root_identity: String,
    config_rev: i64,
    read_only: bool,
    allow_delete: bool,
    cfg: S3Config,
    agent: ureq::Agent,
}

impl S3StorageProvider {
    pub fn from_binding(binding: &DeviceBinding) -> PfsResult<Self> {
        let get = |k: &str| {
            binding
                .params
                .get(k)
                .cloned()
                .ok_or_else(|| PfsError::invalid(format!("s3 plugin missing param '{}'", k)))
        };
        let (secret_key, session_token) = if let Some(raw_secret) = &binding.credential_secret {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(raw_secret) {
                let sk = json
                    .get("secret_key")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        PfsError::new(
                            ErrorCode::PermissionRequired,
                            "s3 credential_secret JSON missing 'secret_key'",
                            "Provide secret_key via device secure storage.",
                        )
                    })?;
                let tok = json
                    .get("session_token")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (sk, tok)
            } else {
                (raw_secret.clone(), None)
            }
        } else {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                "s3 secret key credential missing from secure credential_secret",
                "Provide credential via device secure storage (never plain params).",
            ));
        };
        let cfg = S3Config {
            endpoint: get("endpoint")?,
            region: binding.params.get("region").cloned().unwrap_or_else(|| "us-east-1".into()),
            bucket: get("bucket")?,
            prefix: binding.params.get("prefix").cloned().unwrap_or_default(),
            path_style: binding
                .params
                .get("path_style")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true),
            access_key: get("access_key")?,
            secret_key,
            session_token,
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
        cfg: S3Config,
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

    fn full_key(&self, locator: &str) -> String {
        let p = self.cfg.prefix.trim_matches('/');
        let l = locator.trim_start_matches('/');
        if p.is_empty() {
            l.to_string()
        } else if l.is_empty() {
            p.to_string()
        } else {
            format!("{}/{}", p, l)
        }
    }

    fn build_url(&self, key: Option<&str>, query: &[(&str, &str)]) -> PfsResult<(String, String, String)> {
        let base = Url::parse(self.cfg.endpoint.trim_end_matches('/'))
            .map_err(|_| PfsError::invalid("invalid S3 endpoint URL"))?;
        let scheme = base.scheme();
        let host_raw = base.host_str().ok_or_else(|| PfsError::invalid("missing endpoint host"))?;
        let base_path = base.path().trim_end_matches('/');
        let port = base.port();
        let authority = if self.cfg.path_style {
            match port {
                Some(p) => format!("{}:{}", host_raw, p),
                None => host_raw.to_string(),
            }
        } else {
            match port {
                Some(p) => format!("{}.{}:{}", self.cfg.bucket, host_raw, p),
                None => format!("{}.{}", self.cfg.bucket, host_raw),
            }
        };
        let encoded_path = if self.cfg.path_style {
            match key {
                Some(k) if !k.is_empty() => format!(
                    "{}/{}/{}",
                    base_path,
                    uri_encode(&self.cfg.bucket, false),
                    uri_encode(k, true)
                ),
                _ => format!("{}/{}", base_path, uri_encode(&self.cfg.bucket, false)),
            }
        } else {
            match key {
                Some(k) if !k.is_empty() => format!("{}/{}", base_path, uri_encode(k, true)),
                _ if base_path.is_empty() => "/".to_string(),
                _ => base_path.to_string(),
            }
        };
        let mut qpairs: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
            .collect();
        qpairs.sort();
        let canonical_query = qpairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&");
        let full_url = if canonical_query.is_empty() {
            format!("{}://{}{}", scheme, authority, encoded_path)
        } else {
            format!("{}://{}{}?{}", scheme, authority, encoded_path, canonical_query)
        };
        Ok((full_url, authority, encoded_path))
    }

    fn sign_request(
        &self,
        method: &str,
        canonical_uri: &str,
        query: &[(&str, &str)],
        host: &str,
        payload: &[u8],
        extra_headers: &[(&str, &str)],
    ) -> Vec<(String, String)> {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = sha256_hex(payload);

        let mut hdrs = BTreeMap::new();
        hdrs.insert("host".to_string(), host.to_string());
        hdrs.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
        hdrs.insert("x-amz-date".to_string(), amz_date.clone());
        if let Some(tok) = &self.cfg.session_token {
            hdrs.insert("x-amz-security-token".to_string(), tok.clone());
        }
        for (k, v) in extra_headers {
            hdrs.insert(k.to_lowercase(), v.trim().to_string());
        }

        let canonical_headers: String = hdrs.iter().map(|(k, v)| format!("{}:{}\n", k, v)).collect();
        let signed_headers: String = hdrs.keys().cloned().collect::<Vec<_>>().join(";");
        let mut qpairs: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
            .collect();
        qpairs.sort();
        let canonical_query = qpairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&");

        let auth = sigv4_authorization(
            method,
            canonical_uri,
            &canonical_query,
            &canonical_headers,
            &signed_headers,
            &payload_hash,
            &amz_date,
            &date_stamp,
            &self.cfg.region,
            "s3",
            &self.cfg.access_key,
            &self.cfg.secret_key,
        );

        let mut out = vec![
            ("x-amz-date".to_string(), amz_date),
            ("x-amz-content-sha256".to_string(), payload_hash),
            ("Authorization".to_string(), auth),
        ];
        if let Some(tok) = &self.cfg.session_token {
            out.push(("x-amz-security-token".to_string(), tok.clone()));
        }
        for (k, v) in extra_headers {
            out.push(((*k).to_string(), (*v).to_string()));
        }
        out
    }

    fn execute_raw(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        payload: &[u8],
        extra_headers: &[(&str, &str)],
    ) -> PfsResult<Result<ureq::Response, ureq::Error>> {
        let (url, host, canonical_uri) = self.build_url(key, query)?;
        let mut req = self.agent.request(method, &url);
        for (k, v) in self.sign_request(method, &canonical_uri, query, &host, payload, extra_headers) {
            req = req.set(&k, &v);
        }
        if payload.is_empty() {
            Ok(req.call())
        } else {
            Ok(req.send_bytes(payload))
        }
    }

    fn execute(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        payload: &[u8],
        extra_headers: &[(&str, &str)],
    ) -> PfsResult<ureq::Response> {
        self.execute_raw(method, key, query, payload, extra_headers)?
            .map_err(map_ureq_err)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sigv4_authorization(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    canonical_headers: &str,
    signed_headers: &str,
    payload_hash: &str,
    amz_date: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, canonical_uri, canonical_query, canonical_headers, signed_headers, payload_hash
    );
    let credential_scope = format!("{}/{}/{}/aws4_request", date_stamp, region, service);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        credential_scope,
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{}", secret_key).as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
        access_key, credential_scope, signed_headers, signature
    )
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub fn uri_encode(input: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Strictly validate HTTP `Content-Range: bytes <start>-<end>/<total|*>`.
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
    let Some(range_part) = parts.next() else {
        return (false, None);
    };
    let Some(total_part) = parts.next() else {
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

fn strip_prefix_segment(key: &str, strip_prefix: &str) -> String {
    let norm = strip_prefix.trim_matches('/');
    if norm.is_empty() {
        return key.trim_start_matches('/').to_string();
    }
    let with_slash = format!("{}/", norm);
    if let Some(rest) = key.strip_prefix(&with_slash) {
        rest.to_string()
    } else if key == norm {
        String::new()
    } else {
        key.trim_start_matches('/').to_string()
    }
}

fn map_ureq_err(err: ureq::Error) -> PfsError {
    match err {
        ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => PfsError::new(
            ErrorCode::PermissionRequired,
            "S3 authorization rejected",
            "Verify access key, secret key, and bucket permissions.",
        ),
        ureq::Error::Status(404, _) => PfsError::not_found("S3 object not found"),
        ureq::Error::Status(409, _) | ureq::Error::Status(412, _) => PfsError::rev_conflict("S3 precondition conflict"),
        ureq::Error::Status(429, _) | ureq::Error::Status(503, _) => PfsError::new(
            ErrorCode::RetryLater,
            "S3 rate limited or temporarily unavailable",
            "Retry with backoff.",
        ),
        ureq::Error::Status(code, _) => PfsError::new(
            ErrorCode::StorageError,
            format!("S3 HTTP status {}", code),
            "Inspect endpoint logs or retry after reconciling state.",
        ),
        ureq::Error::Transport(_) => PfsError::new(
            ErrorCode::RetryLater,
            "S3 transport error (outcome may be unknown)",
            "Reconcile remote state before retrying writes or deletes.",
        ),
    }
}

pub fn parse_list_objects_v2(xml: &str, strip_prefix: &str) -> PfsResult<ListPage> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut truncated = false;
    let mut next_token: Option<String> = None;
    let mut current_tag = String::new();
    let mut in_contents = false;
    let mut key = String::new();
    let mut size_str = String::new();
    let mut etag = String::new();
    let mut truncated_str = String::new();
    let mut next_tok_str = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "Contents" {
                    in_contents = true;
                    key.clear();
                    size_str.clear();
                    etag.clear();
                } else if name == "IsTruncated" {
                    truncated_str.clear();
                } else if name == "NextContinuationToken" {
                    next_tok_str.clear();
                }
                current_tag = name;
            }
            Ok(Event::Text(t)) => {
                let val = t.unescape().unwrap_or_default();
                if in_contents {
                    match current_tag.as_str() {
                        "Key" => key.push_str(&val),
                        "Size" => size_str.push_str(&val),
                        "ETag" => etag.push_str(&val),
                        _ => {}
                    }
                } else {
                    match current_tag.as_str() {
                        "IsTruncated" => truncated_str.push_str(&val),
                        "NextContinuationToken" => next_tok_str.push_str(&val),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "Contents" {
                    in_contents = false;
                    let loc = strip_prefix_segment(&key, strip_prefix);
                    let etag_opt = if etag.is_empty() { None } else { Some(etag.clone()) };
                    let weak = is_weak_etag(etag_opt.as_deref());
                    items.push(ObjectInfo {
                        locator: loc,
                        size_bytes: size_str.parse().unwrap_or(0),
                        version_id: None,
                        etag: etag_opt,
                        is_weak_etag: weak,
                        server_sha256: None,
                        last_modified_ms: None,
                    });
                } else if name == "IsTruncated" {
                    truncated = truncated_str.eq_ignore_ascii_case("true");
                } else if name == "NextContinuationToken" && !next_tok_str.is_empty() {
                    next_token = Some(next_tok_str.clone());
                }
                current_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(PfsError::new(ErrorCode::StorageError, format!("S3 XML parse error: {}", e), "Retry listing.")),
            _ => {}
        }
        buf.clear();
    }
    Ok(ListPage {
        items,
        next_cursor: next_token,
        truncated,
    })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut cur = String::new();
    let mut acc = String::new();
    let mut found = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                cur = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if cur == tag {
                    acc.clear();
                    found = true;
                }
            }
            Ok(Event::Text(t)) if cur == tag => {
                acc.push_str(&t.unescape().unwrap_or_default());
            }
            Ok(Event::End(e)) => {
                if found && e.name().as_ref() == tag.as_bytes() {
                    return Some(acc);
                }
                cur.clear();
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

fn parse_list_parts_page(xml: &str) -> (Vec<ConfirmedPart>, bool, Option<String>) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut parts = Vec::new();
    let mut in_part = false;
    let mut cur = String::new();
    let mut pn_str = String::new();
    let mut size_str = String::new();
    let mut etag = String::new();
    let mut trunc_str = String::new();
    let mut marker_str = String::new();
    let mut truncated = false;
    let mut next_marker = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let n = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if n == "Part" {
                    in_part = true;
                    pn_str.clear();
                    size_str.clear();
                    etag.clear();
                } else if n == "IsTruncated" {
                    trunc_str.clear();
                } else if n == "NextPartNumberMarker" {
                    marker_str.clear();
                }
                cur = n;
            }
            Ok(Event::Text(t)) => {
                let val = t.unescape().unwrap_or_default();
                if in_part {
                    match cur.as_str() {
                        "PartNumber" => pn_str.push_str(&val),
                        "Size" => size_str.push_str(&val),
                        "ETag" => etag.push_str(&val),
                        _ => {}
                    }
                } else {
                    match cur.as_str() {
                        "IsTruncated" => trunc_str.push_str(&val),
                        "NextPartNumberMarker" => marker_str.push_str(&val),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref() == b"Part" {
                    in_part = false;
                    let part_num: u32 = pn_str.parse().unwrap_or(0);
                    if part_num > 0 {
                        parts.push(ConfirmedPart {
                            part_number: part_num,
                            size_bytes: size_str.parse().unwrap_or(0),
                            etag: etag.clone(),
                        });
                    }
                } else if name.as_ref() == b"IsTruncated" {
                    truncated = trunc_str.eq_ignore_ascii_case("true");
                } else if name.as_ref() == b"NextPartNumberMarker" && !marker_str.is_empty() {
                    next_marker = Some(marker_str.clone());
                }
                cur.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (parts, truncated, next_marker)
}

impl StorageProvider for S3StorageProvider {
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
        // Verify read/list access first
        self.list_page("", None, 1)?;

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
            let probe_loc = format!(".pfs-probe/{}/{}.bin", safe_scope, new_uuid());
            let target = StorageTarget {
                instance_id: self.instance_id.clone(),
                scope: scope.to_string(),
                locator: probe_loc.clone(),
                expected_version: None,
            };
            let sample = b"pfs-s3-probe-bytes-0123456789";
            let ev = self.upload(&target, sample, CreatePolicy::CreateNewOnly)?;
            // Attempt second CreateNewOnly upload; must fail if backend enforces conditional create
            match self.upload(&target, b"overwrite", CreatePolicy::CreateNewOnly) {
                Err(e) if e.code == ErrorCode::RevConflict => cond_create = CapabilityStatus::Available,
                Ok(_) => {
                    cond_create = CapabilityStatus::Unsupported;
                    warnings.push("S3 backend ignored If-None-Match conditional create; disable direct overwrite assumptions".into());
                }
                Err(_) => cond_create = CapabilityStatus::Unverified,
            }
            let got = self.read(&target)?;
            readback = if got == sample {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unsupported
            };
            let rng = self.read_range(&target, 4, 6)?;
            range_read = if rng.is_partial_slice && rng.bytes == b"s3-pro" {
                CapabilityStatus::Available
            } else {
                warnings.push("S3 Range request did not return verified HTTP 206 slice".into());
                CapabilityStatus::Unsupported
            };
            if self.allow_delete {
                if let Some(vid) = ev.version_id {
                    let del = self.delete_exact(
                        &target,
                        &DeletePrecondition {
                            expected_version: vid,
                            expected_etag: ev.etag,
                            allow_weak_etag: false,
                        },
                        &format!("probe-del-{}", new_uuid()),
                    )?;
                    if matches!(del, DeleteOutcome::Completed { .. }) {
                        exact_del = CapabilityStatus::Available;
                    } else {
                        test_artifacts.push(probe_loc);
                    }
                } else {
                    warnings.push("S3 object versioning disabled or missing VersionId; automatic GC disabled".into());
                    exact_del = CapabilityStatus::Unsupported;
                    test_artifacts.push(probe_loc);
                }
            } else {
                exact_del = CapabilityStatus::Unauthorized;
                test_artifacts.push(probe_loc);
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
            multipart_upload: if self.read_only { CapabilityStatus::Unauthorized } else { CapabilityStatus::Unverified },
            list_parts: if self.read_only { CapabilityStatus::Unauthorized } else { CapabilityStatus::Unverified },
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
        let key = self.full_key(&target.locator);
        match self.execute_raw("HEAD", Some(&key), &[], &[], &[])? {
            Ok(resp) => {
                let size = resp.header("Content-Length").and_then(|s| s.parse().ok()).unwrap_or(0);
                let etag = resp.header("ETag").map(|s| s.to_string());
                let weak = is_weak_etag(etag.as_deref());
                let version_id = resp.header("x-amz-version-id").map(|s| s.to_string());
                let server_sha256 = resp.header("x-amz-checksum-sha256").map(|s| s.to_string());
                Ok(Some(ObjectInfo {
                    locator: target.locator.clone(),
                    size_bytes: size,
                    version_id,
                    etag,
                    is_weak_etag: weak,
                    server_sha256,
                    last_modified_ms: None,
                }))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(e) => Err(map_ureq_err(e)),
        }
    }

    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> PfsResult<ListPage> {
        let full_prefix = self.full_key(prefix);
        let max_keys = limit.clamp(1, 1000).to_string();
        let mut q = vec![("list-type", "2"), ("max-keys", max_keys.as_str())];
        if !full_prefix.is_empty() {
            q.push(("prefix", full_prefix.as_str()));
        }
        if let Some(c) = cursor {
            q.push(("continuation-token", c));
        }
        let resp = self.execute("GET", None, &q, &[], &[])?;
        let xml = resp.into_string().map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry listing."))?;
        let strip = self.cfg.prefix.trim_matches('/');
        parse_list_objects_v2(&xml, strip)
    }

    fn read(&self, target: &StorageTarget) -> PfsResult<Vec<u8>> {
        let key = self.full_key(&target.locator);
        let mut q = Vec::new();
        if let Some(v) = &target.expected_version {
            q.push(("versionId", v.as_str()));
        }
        let resp = self.execute("GET", Some(&key), &q, &[], &[])?;
        let expected_len = resp.header("Content-Length").and_then(|s| s.parse::<u64>().ok());
        let mut out = Vec::new();
        resp.into_reader()
            .read_to_end(&mut out)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry read."))?;
        if let Some(len) = expected_len {
            if (out.len() as u64) != len {
                return Err(PfsError::integrity(format!(
                    "S3 read short body: expected {} bytes, got {}",
                    len,
                    out.len()
                )));
            }
        }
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
        let key = self.full_key(&target.locator);
        let end = offset.checked_add(length - 1).ok_or_else(|| PfsError::invalid("range overflow"))?;
        let range_hdr = format!("bytes={}-{}", offset, end);
        let mut q = Vec::new();
        if let Some(v) = &target.expected_version {
            q.push(("versionId", v.as_str()));
        }
        let resp = self.execute("GET", Some(&key), &q, &[], &[("Range", &range_hdr)])?;
        let status = resp.status();
        let content_range = resp.header("Content-Range").map(|s| s.to_string());
        let mut bytes = Vec::new();
        resp.into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry range read."))?;
        // CRITICAL (S03): never treat HTTP 200 or mismatched Content-Range as a valid partial slice!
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
            return Err(PfsError::new(ErrorCode::PermissionRequired, "S3 binding is read-only", "Authorize write scope."));
        }
        let key = self.full_key(&target.locator);
        let mut extra = Vec::new();
        match policy {
            CreatePolicy::CreateNewOnly => extra.push(("If-None-Match", "*")),
            CreatePolicy::IfMatch => {
                let v = target.expected_version.as_deref().ok_or_else(|| PfsError::invalid("IfMatch requires version/etag"))?;
                extra.push(("If-Match", v));
            }
        }
        let resp = self.execute("PUT", Some(&key), &[], bytes, &extra)?;
        let etag = resp.header("ETag").map(|s| s.to_string());
        let weak = is_weak_etag(etag.as_deref());
        let version_id = resp.header("x-amz-version-id").map(|s| s.to_string());
        // Conservative per §7.4.3: server enforcement of If-None-Match is established by probe(), not assumed per PUT.
        Ok(WriteEvidence {
            locator: target.locator.clone(),
            size_bytes: bytes.len() as u64,
            version_id,
            etag,
            is_weak_etag: weak,
            cipher_sha256: Some(sha256_hex(bytes)),
            conditional_enforced: false,
        })
    }

    fn start_upload(&self, target: &StorageTarget) -> PfsResult<UploadSessionRef> {
        if self.read_only {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "S3 binding is read-only", "Authorize write scope."));
        }
        let key = self.full_key(&target.locator);
        let resp = self.execute("POST", Some(&key), &[("uploads", "")], &[], &[])?;
        let xml = resp.into_string().map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry start_upload."))?;
        let upload_id = extract_xml_tag(&xml, "UploadId")
            .ok_or_else(|| PfsError::new(ErrorCode::StorageError, "missing UploadId in S3 response", "Inspect S3 compatibility."))?;
        Ok(UploadSessionRef {
            session_id: upload_id,
            locator: target.locator.clone(),
            instance_id: self.instance_id.clone(),
        })
    }

    fn resume_upload(&self, session: &UploadSessionRef) -> PfsResult<UploadProgress> {
        let key = self.full_key(&session.locator);
        let mut all_parts = Vec::new();
        let mut marker: Option<String> = None;
        for _ in 0..1000 {
            let mut q = vec![("uploadId", session.session_id.as_str())];
            if let Some(m) = marker.as_deref() {
                q.push(("part-number-marker", m));
            }
            let resp = self.execute("GET", Some(&key), &q, &[], &[])?;
            let xml = resp.into_string().map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry resume_upload."))?;
            let (page_parts, truncated, next_marker) = parse_list_parts_page(&xml);
            all_parts.extend(page_parts);
            if !truncated {
                break;
            }
            match next_marker {
                Some(nm) if marker.as_deref() != Some(nm.as_str()) => marker = Some(nm),
                _ => {
                    return Err(PfsError::new(
                        ErrorCode::StorageError,
                        "S3 ListParts truncated without advancing part-number-marker",
                        "Inspect S3 multipart compatibility.",
                    ));
                }
            }
        }
        all_parts.sort_by_key(|p| p.part_number);
        let mut contiguous = 0u64;
        let mut expected = 1u32;
        for p in &all_parts {
            if p.part_number == expected {
                contiguous += p.size_bytes;
                expected += 1;
            } else {
                break;
            }
        }
        Ok(UploadProgress {
            session: session.clone(),
            confirmed_parts: all_parts,
            contiguous_bytes: contiguous,
        })
    }

    fn write_part(&self, session: &UploadSessionRef, part_number: u32, bytes: &[u8]) -> PfsResult<ConfirmedPart> {
        if self.read_only {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "S3 binding is read-only", "Authorize write scope."));
        }
        if part_number == 0 || part_number > 10_000 {
            return Err(PfsError::invalid("S3 part_number must be in 1..=10000"));
        }
        let key = self.full_key(&session.locator);
        let pn = part_number.to_string();
        let resp = self.execute(
            "PUT",
            Some(&key),
            &[("partNumber", &pn), ("uploadId", &session.session_id)],
            bytes,
            &[],
        )?;
        let etag = resp.header("ETag").unwrap_or_default().to_string();
        Ok(ConfirmedPart {
            part_number,
            size_bytes: bytes.len() as u64,
            etag,
        })
    }

    fn finish_upload(&self, session: &UploadSessionRef, parts: &[ConfirmedPart]) -> PfsResult<WriteEvidence> {
        if self.read_only {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "S3 binding is read-only", "Authorize write scope."));
        }
        if parts.is_empty() {
            return Err(PfsError::invalid("cannot finish S3 multipart upload with zero parts"));
        }
        let key = self.full_key(&session.locator);
        let mut sorted = parts.to_vec();
        sorted.sort_by_key(|p| p.part_number);
        let mut prev_pn = 0u32;
        let mut body = String::from("<CompleteMultipartUpload>");
        let mut total_bytes = 0u64;
        for p in &sorted {
            if p.part_number == 0 || p.part_number <= prev_pn {
                return Err(PfsError::invalid("S3 multipart part numbers must be strictly increasing >= 1"));
            }
            prev_pn = p.part_number;
            total_bytes += p.size_bytes;
            body.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                p.part_number,
                xml_escape(&p.etag)
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        let resp = self.execute(
            "POST",
            Some(&key),
            &[("uploadId", &session.session_id)],
            body.as_bytes(),
            &[("Content-Type", "application/xml")],
        )?;
        let version_id = resp.header("x-amz-version-id").map(|s| s.to_string());
        let xml = resp.into_string().unwrap_or_default();
        // S3 CompleteMultipartUpload may return HTTP 200 with an <Error> body on failure!
        if xml.contains("<Error>") {
            let code = extract_xml_tag(&xml, "Code").unwrap_or_else(|| "Unknown".into());
            return Err(PfsError::new(
                ErrorCode::StorageError,
                format!("S3 CompleteMultipartUpload failed inside HTTP 200 body: {}", code),
                "Inspect multipart session and retry or abort.",
            ));
        }
        let etag = extract_xml_tag(&xml, "ETag");
        let weak = is_weak_etag(etag.as_deref());
        // Note: multipart ETag is NOT full SHA-256; caller must read back to verify cipher digest!
        Ok(WriteEvidence {
            locator: session.locator.clone(),
            size_bytes: total_bytes,
            version_id,
            etag,
            is_weak_etag: weak,
            cipher_sha256: None,
            conditional_enforced: false,
        })
    }

    fn verify(&self, target: &StorageTarget) -> PfsResult<ProviderEvidence> {
        let info = self
            .stat(target)?
            .ok_or_else(|| PfsError::not_found("S3 object missing during verify"))?;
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
                proof_json: serde_json::json!({
                    "reason": "binding forbids delete",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string(),
            });
        }
        if precondition.expected_version.trim().is_empty() {
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({
                    "reason": "missing exact versionId precondition",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string(),
            });
        }
        if is_weak_etag(precondition.expected_etag.as_deref()) && !precondition.allow_weak_etag {
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({
                    "reason": "weak ETag cannot authorize exact delete",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string(),
            });
        }
        let key = self.full_key(&target.locator);
        let q = [("versionId", precondition.expected_version.as_str())];
        match self.execute_raw("DELETE", Some(&key), &q, &[], &[])? {
            Ok(resp) if resp.status() == 200 || resp.status() == 204 => {
                if resp.header("x-amz-delete-marker").map(|s| s.eq_ignore_ascii_case("true")).unwrap_or(false) {
                    return Ok(DeleteOutcome::Unknown {
                        delete_request_id: Some(request_id.to_string()),
                        reason: "S3 returned delete marker instead of confirming physical version removal".into(),
                    });
                }
                Ok(DeleteOutcome::Completed {
                    delete_request_id: request_id.to_string(),
                    target_version: precondition.expected_version.clone(),
                })
            }
            Err(ureq::Error::Status(403, _)) => Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: serde_json::json!({
                    "http_status": 403,
                    "reason": "access denied before delete execution",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string(),
            }),
            // CRITICAL (R01c): generic errors, 5xx, timeouts MUST map to Unknown, NEVER Refused/Failed!
            Err(e) => Ok(DeleteOutcome::Unknown {
                delete_request_id: Some(request_id.to_string()),
                reason: format!("ambiguous S3 delete outcome: {}", redact_log_text(&e.to_string())),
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
            reason: "S3-compatible API does not provide verifiable async delete termination proof".into(),
        })
    }

    fn cancel_delete(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        Ok(DeleteStatusEvidence::StillInFlightOrUnknown {
            delete_request_id: request_id.to_string(),
            reason: "S3-compatible API cannot prove cancellation of an in-flight DELETE".into(),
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
    fn parses_list_objects_v2_and_detects_truncation_and_prefix_boundary() {
        let xml = r#"<ListBucketResult>
            <IsTruncated>true</IsTruncated>
            <NextContinuationToken>tok-2</NextContinuationToken>
            <Contents><Key>pfs/objects/a.bin</Key><Size>32</Size><ETag>&quot;abc&quot;</ETag></Contents>
            <Contents><Key>pfs2/objects/b.bin</Key><Size>96</Size><ETag>W/&quot;def&quot;</ETag></Contents>
        </ListBucketResult>"#;
        let page = parse_list_objects_v2(xml, "pfs").unwrap();
        assert!(page.truncated);
        assert_eq!(page.next_cursor.as_deref(), Some("tok-2"));
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].locator, "objects/a.bin");
        assert!(!page.items[0].is_weak_etag);
        // Must NOT strip "pfs" from "pfs2/..."!
        assert_eq!(page.items[1].locator, "pfs2/objects/b.bin");
        assert!(page.items[1].is_weak_etag);
    }

    #[test]
    fn content_range_and_list_parts_and_xml_escape() {
        assert_eq!(verify_content_range(Some("bytes 4-9/20"), 4, 9, 6), (true, Some(20)));
        assert_eq!(verify_content_range(Some("bytes 0-19/20"), 4, 9, 20), (false, Some(20)));
        assert_eq!(verify_content_range(Some("bytes 4-9/20"), 4, 9, 5), (false, Some(20)));
        assert_eq!(verify_content_range(None, 4, 9, 6), (false, None));

        let lp = r#"<ListPartsResult><IsTruncated>true</IsTruncated><NextPartNumberMarker>2</NextPartNumberMarker>
            <Part><PartNumber>1</PartNumber><Size>5</Size><ETag>"e1"</ETag></Part>
            <Part><PartNumber>2</PartNumber><Size>7</Size><ETag>"e2"</ETag></Part>
        </ListPartsResult>"#;
        let (parts, trunc, nm) = parse_list_parts_page(lp);
        assert!(trunc);
        assert_eq!(nm.as_deref(), Some("2"));
        assert_eq!(parts.len(), 2);
        assert_eq!(xml_escape("\"a&<b\""), "&quot;a&amp;&lt;b&quot;");
    }

    #[test]
    fn sigv4_signature_deterministic() {
        let auth = sigv4_authorization(
            "GET",
            "/bucket/key",
            "list-type=2",
            "host:s3.example.com\nx-amz-content-sha256:e3b0c442\nx-amz-date:20261227T000000Z\n",
            "host;x-amz-content-sha256;x-amz-date",
            "e3b0c442",
            "20261227T000000Z",
            "20261227",
            "us-east-1",
            "s3",
            "AKIAEXAMPLE",
            "SECRETEXAMPLE",
        );
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20261227/us-east-1/s3/aws4_request"));
        assert!(auth.contains("Signature="));
    }
}
