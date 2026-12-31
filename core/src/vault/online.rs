//! Detached pins and in-memory readers for committed remote recovery points.
//! The caller owns transport and credentials. This module has no network access.
use super::*;
use crate::grants::GrantedIndex;
use offline::{MAX_BUNDLE_BYTES, MAX_BUNDLE_MANIFEST, MAX_OFFLINE_READ, descriptor, index_point};

pub const ONLINE_PIN_SCHEMA: u32 = 1;
pub const MAX_ONLINE_PIN: u64 = 8192;
pub const MAX_ONLINE_WHOLE: u64 = 8 * 1024 * 1024;

/// Keep portable exports and the in-memory reader on the same limits.
pub fn validate_catalog_bounds(p: &Point, manifest_len: u64) -> Result<()> {
    ensure!(
        (40..=MAX_BUNDLE_MANIFEST).contains(&manifest_len),
        "ONLINE_DESCRIPTOR_LIMIT"
    );
    let _ = index_point(p, |_| true)?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlinePin {
    pub schema: u32,
    pub plugin: String,
    /// HTTPS vault root, including the bucket or WebDAV base and object prefix.
    pub endpoint: String,
    pub region: String,
    pub point: String,
    pub header: String,
    pub manifest: String,
}

fn is_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl OnlinePin {
    pub fn from_trust_code(bytes: &[u8], code: &str) -> Result<Self> {
        ensure!(
            bytes.len() as u64 <= MAX_ONLINE_PIN && is_digest(code),
            "INVALID_ONLINE_PIN"
        );
        ensure!(digest(bytes) == code, "ONLINE_PIN_MISMATCH");
        let p: Self = serde_json::from_slice(bytes).context("INVALID_ONLINE_PIN")?;
        p.validate()?;
        Ok(p)
    }

    pub fn validate(&self) -> Result<()> {
        // The HTTPS transport additionally parses the authority and rejects
        // userinfo, escapes in paths, dot segments, queries and fragments.
        ensure!(
            self.schema == ONLINE_PIN_SCHEMA
                && matches!(self.plugin.as_str(), "s3" | "webdav")
                && self.endpoint.starts_with("https://")
                && self.endpoint.len() <= 2048
                && self.endpoint.ends_with('/')
                && is_digest(&self.header)
                && is_digest(&self.manifest)
                && canonical_id(&self.point),
            "INVALID_ONLINE_PIN"
        );
        ensure!(
            (self.plugin == "webdav" && self.region.is_empty())
                || (self.plugin == "s3"
                    && (1..=64).contains(&self.region.len())
                    && self
                        .region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')),
            "INVALID_ONLINE_PIN"
        );
        Ok(())
    }
}

pub struct OnlineSession {
    cipher: Vault,
    point: String,
    header: Vec<u8>,
    manifest: Vec<u8>,
    assets: BTreeMap<String, Object>,
    index: GrantedIndex,
}

impl OnlineSession {
    pub fn open(pin: &OnlinePin, header: &[u8], manifest: &[u8], material: &[u8]) -> Result<Self> {
        pin.validate()?;
        ensure!(
            (2..=4096).contains(&header.len())
                && (40..=MAX_BUNDLE_MANIFEST).contains(&(manifest.len() as u64)),
            "ONLINE_DESCRIPTOR_LIMIT"
        );
        ensure!(
            digest(header) == pin.header && digest(manifest) == pin.manifest,
            "ONLINE_PIN_CHANGED"
        );
        let h: Header = serde_json::from_slice(header).context("INVALID_VAULT_HEADER")?;
        ensure!(
            h.format == crate::protocol::VAULT_FORMAT,
            "UNSUPPORTED_FORMAT"
        );
        uuid(&h.vault_id)?;
        let cipher = Vault::derive_material(PathBuf::new(), h.vault_id, material)?;
        ensure!(
            cipher.blob(b"pfs/v1/key-check") == h.key_check,
            "WRONG_RECOVERY_KEY"
        );
        let p = cipher.decode_manifest(&pin.point, manifest)?;
        let (index, _) = index_point(&p, |_| true)?;
        let mut assets = BTreeMap::new();
        let mut generations = BTreeSet::new();
        ensure!(
            p.objects
                .values()
                .all(|obj| generations.insert(&obj.generation)),
            "INVALID_MAPPING"
        );
        for e in p.entries {
            ensure!(
                assets
                    .insert(e.asset, p.objects[&e.blob_id].clone())
                    .is_none(),
                "INVALID_MAPPING"
            );
        }
        Ok(Self {
            cipher,
            point: pin.point.clone(),
            header: header.to_vec(),
            manifest: manifest.to_vec(),
            assets,
            index,
        })
    }

    pub fn summary(&self) -> Value {
        json!({"point": self.point, "assets": self.assets.len()})
    }

    pub fn page(
        &self,
        text: &str,
        filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Value> {
        let p = self.index.page(text, filter, offset, limit)?;
        let items: Vec<_> = p
            .items
            .into_iter()
            .map(|item| {
                let asset = item.id.split_once(':').expect("generated by index").0;
                json!({"asset": asset, "name": item.name, "kind": item.kind,
                "size": self.assets[asset].size, "cached": false})
            })
            .collect();
        Ok(json!({"items":items, "next":p.next}))
    }

    pub fn object(&self, asset: &str) -> Result<&Object> {
        self.assets.get(asset).context("UNKNOWN_ASSET")
    }

    /// Construct a portable descriptor from this authenticated point. Its
    /// selected ciphertext still needs to pass full bundle verification.
    pub fn offline_descriptor(&self, asset: &str) -> Result<Vec<u8>> {
        let (bytes, _) = descriptor(
            &self.point,
            &self.header,
            &self.manifest,
            std::iter::once(self.object(asset)?),
            MAX_BUNDLE_BYTES,
        )?;
        Ok(bytes)
    }

    pub fn read(
        &self,
        asset: &str,
        offset: u64,
        len: usize,
        mut read: impl FnMut(&Object, u64, &mut [u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        ensure!(len <= MAX_OFFLINE_READ, "REQUEST_TOO_LARGE");
        let obj = self.object(asset)?;
        self.cipher
            .read_cipher_range(obj, obj.cipher_size, offset, len, |off, bytes| {
                read(obj, off, bytes)
            })
    }

    pub fn read_whole(
        &self,
        asset: &str,
        offset: u64,
        len: usize,
        limit: u64,
        whole: &[u8],
    ) -> Result<Vec<u8>> {
        let obj = self.object(asset)?;
        ensure!(
            obj.cipher_size <= limit.min(MAX_ONLINE_WHOLE),
            "WHOLE_OBJECT_LIMIT"
        );
        ensure!(
            whole.len() as u64 == obj.cipher_size && digest(whole) == obj.cipher_sha256,
            "INTEGRITY_FAILED"
        );
        self.read(asset, offset, len, |_, off, out| {
            out.copy_from_slice(&whole[off as usize..off as usize + out.len()]);
            Ok(())
        })
    }
}
