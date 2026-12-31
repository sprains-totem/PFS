//! Single-point, bounded offline bundles. The detached trust code names the
//! exact descriptor, which in turn commits to each included ciphertext.
use super::*;
use crate::grants::{GrantedIndex, GrantedItem, MAX_GRANTED_ITEMS};

pub const OFFLINE_FORMAT: u32 = 1;
pub const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_BUNDLE_MANIFEST: u64 = 8 * 1024 * 1024;
pub const MAX_OFFLINE_READ: usize = 256 * 1024;
const BUNDLE_MAGIC: &[u8; 8] = b"PFSBNDL1";
const PREFIX: usize = 8 + 36 + 4 + 4 + 4;
const RECORD: usize = 36 + 8 + 32;

#[derive(Clone, Debug)]
struct Segment {
    offset: u64,
    bytes: u64,
    sha256: [u8; 32],
}

struct Bundle {
    path: PathBuf,
    stamp: Stamp,
    point: String,
    header: Vec<u8>,
    manifest: Vec<u8>,
    objects: BTreeMap<String, Segment>,
}

fn check_code(code: &str) -> Result<()> {
    ensure!(
        code.len() == 64
            && code
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "INVALID_OFFLINE_CODE"
    );
    Ok(())
}

fn bounds(header: u64, manifest: u64, objects: usize) -> Result<()> {
    ensure!(
        (2..=4096).contains(&header)
            && (40..=MAX_BUNDLE_MANIFEST).contains(&manifest)
            && objects <= MAX_GRANTED_ITEMS,
        "OFFLINE_DESCRIPTOR_LIMIT"
    );
    Ok(())
}

/// Encode the authenticated metadata that names the exact contents of a bundle.
/// Objects must be provided in their canonical generation order.
pub(super) fn descriptor<'a>(
    point: &str,
    header: &[u8],
    manifest: &[u8],
    objects: impl ExactSizeIterator<Item = &'a Object>,
    max_bytes: u64,
) -> Result<(Vec<u8>, u64)> {
    let count = objects.len();
    bounds(header.len() as u64, manifest.len() as u64, count)?;
    let mut descriptor =
        Vec::with_capacity(PREFIX + header.len() + manifest.len() + count * RECORD);
    descriptor.extend_from_slice(BUNDLE_MAGIC);
    descriptor.extend_from_slice(point.as_bytes());
    descriptor.extend_from_slice(&(header.len() as u32).to_be_bytes());
    descriptor.extend_from_slice(&(manifest.len() as u32).to_be_bytes());
    descriptor.extend_from_slice(&(count as u32).to_be_bytes());
    descriptor.extend_from_slice(header);
    descriptor.extend_from_slice(manifest);
    let mut size = (descriptor.len() + count * RECORD) as u64;
    for obj in objects {
        descriptor.extend_from_slice(obj.generation.as_bytes());
        descriptor.extend_from_slice(&obj.cipher_size.to_be_bytes());
        let sha = hex::decode(&obj.cipher_sha256)?;
        ensure!(sha.len() == 32, "INVALID_OFFLINE_MANIFEST");
        descriptor.extend_from_slice(&sha);
        size = size
            .checked_add(obj.cipher_size)
            .context("OFFLINE_BUNDLE_LIMIT")?;
    }
    ensure!(
        size <= max_bytes && size <= MAX_BUNDLE_BYTES,
        "OFFLINE_BUNDLE_LIMIT"
    );
    Ok((descriptor, size))
}

impl Bundle {
    fn open(path: &Path, code: &str) -> Result<Self> {
        check_code(code)?;
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "INVALID_OFFLINE_BUNDLE"
        );
        let path = path.canonicalize()?;
        let stamp = Stamp::at(&path)?;
        ensure!(
            (PREFIX as u64..=MAX_BUNDLE_BYTES).contains(&stamp.size),
            "OFFLINE_BUNDLE_LIMIT"
        );
        let mut file = stamp.open(&path)?;
        let mut prefix = [0; PREFIX];
        file.read_exact(&mut prefix)?;
        ensure!(&prefix[..8] == BUNDLE_MAGIC, "UNSUPPORTED_OFFLINE_FORMAT");
        let a = u32::from_be_bytes(prefix[44..48].try_into()?) as usize;
        let b = u32::from_be_bytes(prefix[48..52].try_into()?) as usize;
        let n = u32::from_be_bytes(prefix[52..56].try_into()?) as usize;
        bounds(a as u64, b as u64, n)?;
        let mut offset = (PREFIX + a + b + n * RECORD) as u64;
        ensure!(offset <= stamp.size, "OFFLINE_BUNDLE_TRUNCATED");
        let mut descriptor = vec![0; a + b + n * RECORD];
        file.read_exact(&mut descriptor)?;
        let mut hash = Sha256::new();
        hash.update(prefix);
        hash.update(&descriptor);
        ensure!(
            hex::encode(hash.finalize()) == code,
            "OFFLINE_CODE_MISMATCH"
        );
        let point = std::str::from_utf8(&prefix[8..44])?.to_owned();
        uuid(&point)?;
        let mut objects = BTreeMap::new();
        for r in descriptor[a + b..].as_chunks::<RECORD>().0 {
            let generation = std::str::from_utf8(&r[..36])?.to_owned();
            uuid(&generation)?;
            let bytes = u64::from_be_bytes(r[36..44].try_into()?);
            ensure!(
                bytes >= OBJECT_HEADER
                    && bytes <= stamp.size - offset
                    && objects
                        .last_key_value()
                        .is_none_or(|(g, _)| g < &generation),
                "INVALID_OFFLINE_OBJECT_TABLE"
            );
            objects.insert(
                generation,
                Segment {
                    offset,
                    bytes,
                    sha256: r[44..].try_into()?,
                },
            );
            offset += bytes;
        }
        ensure!(offset == stamp.size, "OFFLINE_BUNDLE_LENGTH_MISMATCH");
        stamp.check(&path, &file)?;
        let mut manifest = descriptor;
        manifest.truncate(a + b);
        let header = manifest[..a].to_vec();
        // Keep the large manifest in the original allocation.
        manifest.drain(..a);
        Ok(Self {
            path,
            stamp,
            point,
            header,
            manifest,
            objects,
        })
    }

    fn verify_ciphertext(&self, mut progress: impl FnMut() -> Result<()>) -> Result<()> {
        let mut file = self.stamp.open(&self.path)?;
        if let Some(first) = self.objects.values().next() {
            file.seek(SeekFrom::Start(first.offset))?;
        }
        let mut buf = vec![0; MAX_OFFLINE_READ];
        for segment in self.objects.values() {
            let mut remains = segment.bytes;
            let mut hash = Sha256::new();
            while remains != 0 {
                progress()?;
                let count = remains.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..count])?;
                hash.update(&buf[..count]);
                remains -= count as u64;
            }
            ensure!(
                Into::<[u8; 32]>::into(hash.finalize()) == segment.sha256,
                "INTEGRITY_FAILED"
            );
        }
        progress()?;
        self.stamp.check(&self.path, &file)
    }
}

/// Confirm both the detached descriptor and every included ciphertext before
/// the host makes an import visible. This does not require the recovery key.
pub fn verify_bundle(path: &Path, code: &str, progress: impl FnMut() -> Result<()>) -> Result<()> {
    Bundle::open(path, code)?.verify_ciphertext(progress)
}

impl Vault {
    /// Stream ciphertext from a known recovery point into a portable bundle.
    /// Use a separate authenticated channel for the returned trust code.
    pub fn export_offline(
        &self,
        point: &str,
        output: &Path,
        assets: &[String],
        metadata_only: bool,
        max_bytes: u64,
    ) -> Result<Value> {
        ensure!(
            (PREFIX as u64..=MAX_BUNDLE_BYTES).contains(&max_bytes),
            "OFFLINE_BUNDLE_LIMIT"
        );
        ensure!(
            !metadata_only || assets.is_empty(),
            "INVALID_OFFLINE_SELECTION"
        );
        let point_path = self.point_path(point)?;
        let manifest = read_bounded(
            &point_path,
            40,
            MAX_BUNDLE_MANIFEST,
            "OFFLINE_DESCRIPTOR_LIMIT",
        )?;
        let p = self.decode_manifest(point, &manifest)?;
        let header = read_bounded(
            &safe_child(&self.root, Path::new("vault.meta.json"))?,
            2,
            4096,
            "INVALID_VAULT_HEADER",
        )?;
        let decoded: Header = serde_json::from_slice(&header)?;
        ensure!(
            decoded.vault_id == self.id
                && decoded.format == crate::protocol::VAULT_FORMAT
                && decoded.key_check == self.blob(b"pfs/v1/key-check"),
            "INVALID_VAULT_HEADER"
        );
        if let Some(plan) = &self.replica {
            ensure!(plan.header == digest(&header), "REPLICA_HEADER_CHANGED");
        }
        let mut by_asset = BTreeMap::new();
        for e in &p.entries {
            ensure!(
                by_asset.insert(e.asset.as_str(), e).is_none(),
                "INVALID_OFFLINE_MANIFEST"
            );
        }
        let mut selected = BTreeMap::new();
        if !metadata_only {
            let mut include = |e: &Entry| -> Result<()> {
                let obj = &p.objects[&e.blob_id];
                if let Some(previous) = selected.insert(obj.generation.as_str(), obj) {
                    ensure!(previous == obj, "INVALID_OFFLINE_MANIFEST");
                }
                Ok(())
            };
            if assets.is_empty() {
                for e in &p.entries {
                    include(e)?;
                }
            } else {
                for asset in assets {
                    include(by_asset.get(asset.as_str()).context("UNKNOWN_ASSET")?)?;
                }
            }
        }
        // Apply the same index limits during export so the resulting bundle is
        // usable by the phone. Clear the offline path index before copying.
        let (index, _) = index_point(&p, |obj| selected.contains_key(obj.generation.as_str()))?;
        drop(index);

        let (descriptor, size) = descriptor(
            point,
            &header,
            &manifest,
            selected.values().copied(),
            max_bytes,
        )?;

        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let name = output.file_name().context("INVALID_PATH")?;
        ensure!(!parent.starts_with(&self.root), "OFFLINE_OUTPUT_IN_VAULT");
        publish(&parent.join(name), |writer| {
            writer.write_all(&descriptor)?;
            let mut buf = vec![0; MAX_OFFLINE_READ];
            for obj in selected.values() {
                let path = self.object_path(&obj.generation)?;
                self.verify_cipher_file(obj, &path)?;
                let stamp = Stamp::at(&path)?;
                Self::check_length(obj, stamp.size)?;
                let mut file = stamp.open(&path)?;
                let mut hash = Sha256::new();
                let mut remains = stamp.size;
                while remains != 0 {
                    let count = remains.min(buf.len() as u64) as usize;
                    file.read_exact(&mut buf[..count])?;
                    hash.update(&buf[..count]);
                    writer.write_all(&buf[..count])?;
                    remains -= count as u64;
                }
                stamp.check(&path, &file)?;
                ensure!(
                    hex::encode(hash.finalize()) == obj.cipher_sha256,
                    "INTEGRITY_FAILED"
                );
            }
            Ok(())
        })?;
        let cached = p
            .entries
            .iter()
            .filter(|e| selected.contains_key(p.objects[&e.blob_id].generation.as_str()))
            .count();
        Ok(json!({
            "offline_format": OFFLINE_FORMAT,
            "point": point,
            "trust_code": digest(descriptor),
            "bytes": size,
            "assets": p.entries.len(),
            "available_assets": cached,
            "objects": selected.len(),
        }))
    }
}

/// One in-memory unlock. No key persists and there is no remote or filesystem
/// write method. A page may include entries with no local ciphertext.
pub struct OfflineSession {
    cipher: Vault,
    bundle: Bundle,
    assets: BTreeMap<String, Object>,
    index: GrantedIndex,
    available_assets: usize,
}

pub(super) fn index_point(
    p: &Point,
    available: impl Fn(&Object) -> bool,
) -> Result<(GrantedIndex, usize)> {
    let mut index = GrantedIndex::default();
    let mut count = 0;
    for e in &p.entries {
        let obj = &p.objects[&e.blob_id];
        count += usize::from(available(obj));
        for (i, path) in e.paths.iter().enumerate() {
            let path = path
                .strip_prefix("files")
                .context("INVALID_OFFLINE_MANIFEST")?;
            index.insert(GrantedItem {
                id: format!("{}:{i}", e.asset),
                name: crate::text(path)?.to_owned(),
                mime: String::new(),
                size: Some(obj.size),
                directory: false,
            })?;
        }
    }
    Ok((index, count))
}

impl OfflineSession {
    pub fn open(path: &Path, code: &str, material: &[u8]) -> Result<Self> {
        let mut bundle = Bundle::open(path, code)?;
        let header: Header = serde_json::from_slice(&bundle.header)?;
        ensure!(
            header.format == crate::protocol::VAULT_FORMAT,
            "UNSUPPORTED_FORMAT"
        );
        uuid(&header.vault_id)?;
        let cipher = Vault::derive_material(PathBuf::new(), header.vault_id, material)?;
        ensure!(
            cipher.blob(b"pfs/v1/key-check") == header.key_check,
            "WRONG_RECOVERY_KEY"
        );
        let p = cipher.decode_manifest(&bundle.point, &std::mem::take(&mut bundle.manifest))?;
        bundle.header = Vec::new();
        let mut catalog = BTreeMap::new();
        for obj in p.objects.values() {
            ensure!(
                catalog.insert(obj.generation.as_str(), obj).is_none(),
                "INVALID_OFFLINE_MANIFEST"
            );
        }
        for (generation, segment) in &bundle.objects {
            let obj = catalog
                .get(generation.as_str())
                .context("UNKNOWN_OFFLINE_OBJECT")?;
            ensure!(
                obj.cipher_size == segment.bytes
                    && hex::encode(segment.sha256) == obj.cipher_sha256,
                "INTEGRITY_FAILED"
            );
        }
        let (index, available_assets) =
            index_point(&p, |obj| bundle.objects.contains_key(&obj.generation))?;
        let mut assets = BTreeMap::new();
        for e in p.entries {
            ensure!(
                assets
                    .insert(e.asset, p.objects[&e.blob_id].clone())
                    .is_none(),
                "INVALID_OFFLINE_MANIFEST"
            );
        }
        Ok(Self {
            cipher,
            bundle,
            assets,
            index,
            available_assets,
        })
    }

    pub fn summary(&self) -> Value {
        json!({
            "point": self.bundle.point, "bytes": self.bundle.stamp.size,
            "assets": self.assets.len(), "available_assets": self.available_assets,
        })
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
                let obj = &self.assets[asset];
                json!({"asset": asset, "name": item.name, "kind": item.kind, "size": obj.size,
                "cached": self.bundle.objects.contains_key(&obj.generation)})
            })
            .collect();
        Ok(json!({"items":items, "next":p.next}))
    }

    pub fn read(&self, asset: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        ensure!(len <= MAX_OFFLINE_READ, "REQUEST_TOO_LARGE");
        let obj = self.assets.get(asset).context("UNKNOWN_ASSET")?;
        let segment = self
            .bundle
            .objects
            .get(&obj.generation)
            .context("OFFLINE_CONTENT_MISSING")?;
        let mut file = self.bundle.stamp.open(&self.bundle.path)?;
        let mut result = Zeroizing::new(self.cipher.read_cipher_range(
            obj,
            segment.bytes,
            offset,
            len,
            |off, buf| {
                ensure!(
                    off <= segment.bytes && buf.len() as u64 <= segment.bytes - off,
                    "INTEGRITY_FAILED"
                );
                file.seek(SeekFrom::Start(segment.offset + off))?;
                file.read_exact(buf)?;
                Ok(())
            },
        )?);
        self.bundle.stamp.check(&self.bundle.path, &file)?;
        Ok(std::mem::take(&mut *result))
    }
}
