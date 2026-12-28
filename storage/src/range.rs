//! Direct reads of a specific trusted recovery point. Never uses listings to
//! select a point or a generation, and never writes either to the backend.
use super::{
    transfer::{self, TrustedPoint},
    *,
};
use pfs_core::vault::{
    MAX_READ_BYTES, Object,
    online::{ONLINE_PIN_SCHEMA, OnlinePin, validate_catalog_bounds},
};

pub struct PointReader<'a> {
    store: &'a dyn Store,
    point: TrustedPoint,
}

impl Session {
    /// Export the exact trusted point for a read-only HTTPS client. Inspect
    /// the binding and authenticate the manifest with the desktop's existing
    /// owner/replica checks before issuing a pin.
    pub fn export_online_pin(
        &self,
        key: &Path,
        point: &str,
        replica: Option<&ReplicaPlan>,
        pin: Option<&RecoveryPin>,
        output: &Path,
    ) -> Result<Value> {
        let binding = self.store.binding();
        let Location::Remote(endpoint) = self.store.location() else {
            bail!("HTTPS_REQUIRED");
        };
        ensure!(endpoint.scheme() == "https", "HTTPS_REQUIRED");
        let endpoint = endpoint.to_string();
        // Android uses the same opaque ASCII object names as the desktop.
        // Only permit base paths with the same unambiguous representation.
        validate_mobile_endpoint(&endpoint)?;
        let trusted = self.open_reader(key, point, replica, pin)?;
        validate_catalog_bounds(&trusted.point.plan, trusted.point.manifest_size()?)?;
        let online = OnlinePin {
            schema: ONLINE_PIN_SCHEMA,
            plugin: binding.plugin.clone(),
            endpoint,
            region: if binding.plugin == "s3" {
                binding.region.clone()
            } else {
                String::new()
            },
            point: point.into(),
            header: trusted.point.header_digest()?,
            manifest: trusted.point.manifest_digest()?,
        };
        online.validate()?;
        let bytes = serde_json::to_vec(&online)?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let output = parent.join(output.file_name().context("INVALID_PATH")?);
        replicate::separate(&output, &[self.store.as_ref()])?;
        publish(&output, |file| Ok(file.write_all(&bytes)?))?;
        Ok(json!({"point":point,"online_pin_schema":ONLINE_PIN_SCHEMA,"trust_code":digest(bytes)}))
    }

    /// Open one immutable point with caller-supplied trust evidence.
    pub fn open_reader(
        &self,
        key: &Path,
        point: &str,
        replica: Option<&ReplicaPlan>,
        pin: Option<&RecoveryPin>,
    ) -> Result<PointReader<'_>> {
        ensure!(
            replica.is_none() || pin.is_none(),
            "CONFLICTING_TRUST_EVIDENCE"
        );
        let store = self.store.as_ref();
        Ok(PointReader {
            store,
            point: transfer::open_point(store, key, point, replica, pin)?,
        })
    }
}

fn validate_mobile_endpoint(endpoint: &str) -> Result<()> {
    let url = url::Url::parse(endpoint)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "UNSAFE_ENDPOINT"
    );
    let path = url.path();
    if path != "/" {
        validate(
            path.strip_prefix('/')
                .and_then(|p| p.strip_suffix('/'))
                .context("INVALID_OBJECT")?,
        )?;
    }
    Ok(())
}

impl PointReader<'_> {
    fn object(&self, asset: &str) -> Result<&Object> {
        let entry = self
            .point
            .plan
            .entries
            .iter()
            .find(|e| e.asset == asset)
            .context("UNKNOWN_ASSET")?;
        self.point
            .plan
            .objects
            .get(&entry.blob_id)
            .context("MISSING_MAPPING")
    }

    /// An opt-in whole-object fallback applies only to missing Range support or
    /// version evidence and only inside a caller-supplied ciphertext byte limit.
    pub fn read(
        &self,
        asset: &str,
        offset: u64,
        len: usize,
        max_whole_bytes: Option<u64>,
    ) -> Result<Vec<u8>> {
        ensure!(len <= MAX_READ_BYTES, "REQUEST_TOO_LARGE");
        let obj = self.object(asset)?;
        let name = format!("objects/{}.bin", obj.generation);
        let observed = self.store.stat(&name)?;
        let vault = &self.point.vault;
        let mut scratch = tempfile::tempfile()?;
        let attempted = vault.read_cipher_range(obj, observed.size, offset, len, |off, out| {
            scratch.set_len(0)?;
            scratch.rewind()?;
            self.store.read_pinned(
                &name,
                &mut scratch,
                &observed,
                Some((off, out.len() as u64)),
            )?;
            scratch.rewind()?;
            scratch.read_exact(out)?;
            Ok(())
        });
        match attempted {
            Err(e)
                if matches!(
                    e.to_string().as_str(),
                    "RANGE_UNSUPPORTED" | "RANGE_VERSION_UNAVAILABLE"
                ) =>
            {
                let Some(limit) = max_whole_bytes else {
                    return Err(e);
                };
                ensure!(obj.cipher_size <= limit, "WHOLE_OBJECT_LIMIT");
                let mut whole = transfer::scratch()?;
                self.store
                    .read_pinned(&name, whole.as_file_mut(), &observed, None)?;
                vault.verify_cipher_file(obj, whole.path())?;
                vault.read_cipher_file_at(obj, whole.path(), offset, len)
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::validate_mobile_endpoint;

    #[test]
    fn mobile_base_must_allow_unambiguous_relative_object_keys() {
        for addr in [
            "https://example.org/",
            "https://example.org:444/bucket/vault_v1/",
            "https://[::1]:444/bucket/",
        ] {
            assert!(validate_mobile_endpoint(addr).is_ok(), "{addr}");
        }
        for addr in [
            "https://example.org//",
            "https://example.org/bucket//vault/",
            "https://example.org/bucket/%2F/",
            "https://example.org/bucket",
            "https://example.org:0/",
            "https://u@example.org/",
            "https://example.org/?obj=x",
            "https://example.org/#data",
            "http://127.0.0.1/",
        ] {
            assert!(validate_mobile_endpoint(addr).is_err(), "{addr}");
        }
    }
}
