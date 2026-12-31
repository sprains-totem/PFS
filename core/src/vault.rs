//! Immutable, authenticated recovery points. No remote deletion operations.
use super::*;
use anyhow::Context;
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, OsRng, Payload, rand_core::RngCore},
};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Seek, SeekFrom},
};
use zeroize::Zeroizing;

const BLOCK: u64 = 65536;
const OBJECT_HEADER: u64 = 32;
const BLOCK_TAG: u64 = 16;
pub const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
pub const PUBLISH_OWNER: &str = "pfs.publish-owner.json";
const MAGIC: &[u8; 8] = b"RCLONE\0\0";
#[cfg(feature = "catalog")]
pub mod import;
pub mod offline;
pub mod online;
mod replica;
use replica::replica_fence;
pub use replica::{
    REPLICA_COMPLETE, REPLICA_INTENT, REPLICA_PLAN_MAX, REPLICA_POINT_LIMIT, ReplicaPlan,
    canonical_id,
};

fn random<const N: usize>() -> [u8; N] {
    let mut buf = [0; N];
    OsRng.fill_bytes(&mut buf);
    buf
}
fn uuid(s: &str) -> Result<()> {
    ensure!(uuid::Uuid::parse_str(s)?.to_string() == s, "INVALID_ID");
    Ok(())
}
fn nonce_at(first: &[u8; 24], index: u64) -> Nonce {
    let mut n = *first;
    let mut carry = index as u128;
    for byte in &mut n {
        carry += *byte as u128;
        *byte = carry as u8;
        carry >>= 8;
    }
    n.into()
}
fn cipher_size(size: u64) -> Result<u64> {
    size.checked_add(OBJECT_HEADER + BLOCK_TAG * size.div_ceil(BLOCK))
        .context("SIZE_OVERFLOW")
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    vault_id: String,
    key_check: String,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub blob_id: String,
    pub generation: String,
    pub nonce: [u8; 24],
    pub size: u64,
    pub sha256: String,
    pub cipher_size: u64,
    pub cipher_sha256: String,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub asset: String,
    pub revision: String,
    pub paths: Vec<PathBuf>,
    pub blob_id: String,
    pub facts: Value,
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub format: u32,
    pub vault_id: String,
    pub id: String,
    pub parent: Option<String>,
    pub started: i64,
    pub finished: i64,
    pub entries: Vec<Entry>,
    pub objects: BTreeMap<String, Object>,
    pub catalog: Value,
}
pub struct Vault {
    root: PathBuf,
    #[cfg(feature = "catalog")]
    key_identity: Option<String>,
    id: String,
    replica: Option<ReplicaPlan>,
    content: XSalsa20Poly1305,
    metadata: XChaCha20Poly1305,
    id_key: Zeroizing<[u8; 32]>,
}
impl Vault {
    pub fn vault_id(&self) -> &str {
        &self.id
    }
    pub fn init(root: &Path, key: &Path) -> Result<Self> {
        let root = platform::canonical(root)?;
        ensure!(
            root.is_dir() && fs::read_dir(&root)?.next().is_none(),
            "NOT_EMPTY"
        );
        let parent = platform::canonical(
            key.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let key = safe_child(
            &parent,
            Path::new(key.file_name().context("INVALID_KEY_LOCATION")?),
        )?;
        #[cfg(windows)]
        ensure!(
            platform::private_access(&root, true)? && platform::private_access(&parent, true)?,
            "INSECURE_WINDOWS_ACL"
        );
        ensure!(!parent.starts_with(&root), "KEY_MUST_BE_SEPARATE");
        let id = id();
        let material = Zeroizing::new(format!(
            "{}\n{}\n",
            hex::encode(random::<32>()),
            hex::encode(random::<32>())
        ));
        publish(&key, |f| Ok(f.write_all(material.as_bytes())?))?;
        for folder in ["objects", "points", "staging"] {
            private_dir(&root.join(folder))?;
        }
        let vault = Self::derive(root.clone(), id.clone(), &key)?;
        publish(&root.join("vault.meta.json"), |f| {
            Ok(serde_json::to_writer(
                f,
                &Header {
                    format: crate::protocol::VAULT_FORMAT,
                    vault_id: id,
                    key_check: vault.blob(b"pfs/v1/key-check"),
                },
            )?)
        })?;
        Ok(vault)
    }
    pub fn open(root: &Path, key: &Path) -> Result<Self> {
        Self::open_pinned(root, key, None)
    }
    /// Open a completed local replica against an optional offline plan. Supplying the
    /// plan also detects the loss or replacement of both on-store markers.
    pub fn open_pinned(root: &Path, key: &Path, expected: Option<&ReplicaPlan>) -> Result<Self> {
        let root = platform::canonical(root)?;
        let replica = replica_fence(&root)?;
        if let Some(expected) = expected {
            ensure!(replica.as_ref() == Some(expected), "REPLICA_PLAN_CHANGED");
        }
        let path = safe_child(&root, Path::new("vault.meta.json"))?;
        let stamp = Stamp::at(&path)?;
        ensure!((2..=4096).contains(&stamp.size), "INVALID_VAULT_HEADER");
        let mut file = stamp.open(&path)?;
        let mut bytes = Vec::new();
        (&mut file).take(stamp.size + 1).read_to_end(&mut bytes)?;
        stamp.check(&path, &file)?;
        ensure!(bytes.len() as u64 == stamp.size, "INVALID_VAULT_HEADER");
        let header: Header = serde_json::from_slice(&bytes)?;
        ensure!(
            header.format == crate::protocol::VAULT_FORMAT,
            "UNSUPPORTED_FORMAT"
        );
        uuid(&header.vault_id)?;
        if let Some(plan) = &replica {
            ensure!(
                plan.header == digest(&bytes) && plan.vault == header.vault_id,
                "REPLICA_HEADER_CHANGED"
            );
        }
        let mut vault = Self::derive(root, header.vault_id, key)?;
        ensure!(
            vault.blob(b"pfs/v1/key-check") == header.key_check,
            "WRONG_RECOVERY_KEY"
        );
        vault.replica = replica;
        Ok(vault)
    }
    fn derive(root: PathBuf, vault_id: String, key: &Path) -> Result<Self> {
        let stamp = Stamp::at(key)?;
        let key = platform::canonical(key)?;
        ensure!(
            platform::private_access(&key, cfg!(windows))?
                && stamp.size == 130
                && !key.starts_with(&root),
            "UNSAFE_KEY_FILE"
        );
        #[cfg(windows)]
        ensure!(stamp.links == 1, "UNSAFE_KEY_FILE");
        let mut file = stamp.open(&key)?;
        #[cfg(windows)]
        ensure!(platform::private_access_handle(&file)?, "UNSAFE_KEY_FILE");
        let mut material = Zeroizing::new([0; 130]);
        file.read_exact(&mut *material)?;
        stamp.check(&key, &file)?;
        let mut vault = Self::derive_material(root, vault_id, &material[..])?;
        #[cfg(feature = "catalog")]
        {
            vault.key_identity = Some(stamp.key);
        }
        #[cfg(not(feature = "catalog"))]
        let _ = &mut vault;
        Ok(vault)
    }
    fn derive_material(root: PathBuf, vault_id: String, material: &[u8]) -> Result<Self> {
        ensure!(material.len() == 130, "INVALID_RECOVERY_KEY");
        let material = std::str::from_utf8(material).context("INVALID_RECOVERY_KEY")?;
        let lines: Vec<_> = material.lines().collect();
        ensure!(
            lines.len() == 2
                && lines
                    .iter()
                    .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "INVALID_RECOVERY_KEY"
        );
        let mut master = Zeroizing::new([0u8; 80]);
        // Params.len is a password-hash encoding hint. scrypt uses the output slice length.
        let params = scrypt::Params::new(14, 8, 1, 32)?;
        scrypt::scrypt(
            lines[0].as_bytes(),
            lines[1].as_bytes(),
            &params,
            &mut master[..],
        )?;
        let content = XSalsa20Poly1305::new_from_slice(&master[..32])
            .map_err(|_| anyhow::anyhow!("INVALID_KEY"))?;
        let kdf = hkdf::Hkdf::<Sha256>::new(Some(vault_id.as_bytes()), &master[..]);
        let mut id_key = Zeroizing::new([0u8; 32]);
        let mut meta = Zeroizing::new([0u8; 32]);
        kdf.expand(b"pfs/v1/id", &mut id_key[..])
            .map_err(|_| anyhow::anyhow!("INVALID_KEY"))?;
        kdf.expand(b"pfs/v1/metadata", &mut meta[..])
            .map_err(|_| anyhow::anyhow!("INVALID_KEY"))?;
        let metadata = XChaCha20Poly1305::new_from_slice(&meta[..])
            .map_err(|_| anyhow::anyhow!("INVALID_KEY"))?;
        Ok(Self {
            root,
            #[cfg(feature = "catalog")]
            key_identity: None,
            id: vault_id,
            replica: None,
            content,
            metadata,
            id_key,
        })
    }
    fn blob(&self, hash: &[u8]) -> String {
        let mut mac =
            <Hmac<Sha256> as Mac>::new_from_slice(&self.id_key[..]).expect("fixed key size");
        mac.update(hash);
        hex::encode(mac.finalize().into_bytes())
    }
    fn object_path(&self, generation: &str) -> Result<PathBuf> {
        uuid(generation)?;
        safe_child(&self.root, Path::new(&format!("objects/{generation}.bin")))
    }
    fn point_path(&self, point: &str) -> Result<PathBuf> {
        uuid(point)?;
        safe_child(&self.root, Path::new(&format!("points/{point}.bin")))
    }
    fn aad(&self, point: &str) -> Vec<u8> {
        format!("pfs/v1/{}/point/{point}", self.id).into_bytes()
    }
    #[cfg(feature = "catalog")]
    fn writer_lock(&self) -> Result<OwnerLock> {
        let writable = || -> Result<()> {
            ensure!(replica_fence(&self.root)?.is_none(), "READ_ONLY_REPLICA");
            ensure!(
                !safe_child(&self.root, Path::new(PUBLISH_OWNER))?.try_exists()?,
                "ROLE_REQUIRED"
            );
            ensure!(self.key_identity.is_some(), "READ_ONLY_KEY");
            Ok(())
        };
        writable()?;
        let path = safe_child(&self.root, Path::new("staging/writer.lock"))?;
        let file = platform::open_state(&path, true)?;
        ensure!(
            Stamp::from_file(&file)?.links == 1 && platform::private_access(&path, true)?,
            "UNSAFE_STATE_FILE"
        );
        if let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
            {
                return Err(error).context("VAULT_BUSY");
            }
            return Err(error.into());
        }
        let lock = OwnerLock(file);
        writable()?;
        Ok(lock)
    }
    #[cfg(feature = "catalog")]
    fn encrypt_file(
        &self,
        path: &Path,
        stamp: &Stamp,
        known: &BTreeMap<String, Object>,
    ) -> Result<Object> {
        self.encrypt_frozen(path, stamp, known, None)
    }

    #[cfg(feature = "catalog")]
    fn encrypt_frozen(
        &self,
        path: &Path,
        stamp: &Stamp,
        known: &BTreeMap<String, Object>,
        expected: Option<&str>,
    ) -> Result<Object> {
        ensure!(
            stamp.key != *self.key_identity.as_ref().context("READ_ONLY_KEY")?,
            "KEY_IN_SOURCE"
        );
        let mut source = stamp.open(path)?;
        let mut stage =
            tempfile::NamedTempFile::new_in(safe_child(&self.root, Path::new("staging"))?)?;
        let mut plain = Sha256::new();
        let mut cipher = Sha256::new();
        let nonce = random::<24>();
        let header = [&MAGIC[..], &nonce[..]].concat();
        stage.write_all(&header)?;
        cipher.update(header);
        let mut buf = vec![0; BLOCK as usize];
        for index in 0..stamp.size.div_ceil(BLOCK) {
            let len = (stamp.size - index * BLOCK).min(BLOCK) as usize;
            source.read_exact(&mut buf[..len])?;
            plain.update(&buf[..len]);
            let block = self
                .content
                .encrypt(&nonce_at(&nonce, index), &buf[..len])
                .map_err(|_| anyhow::anyhow!("ENCRYPT_FAILED"))?;
            stage.write_all(&block)?;
            cipher.update(block);
        }
        stamp.check(path, &source)?;
        let hash = plain.finalize();
        let sha256 = hex::encode(hash);
        ensure!(
            expected.is_none_or(|pin| pin == sha256),
            "IMPORT_SOURCE_CHANGED"
        );
        let blob_id = self.blob(&hash);
        if let Some(obj) = known.get(&blob_id)
            && self.verify_object(obj, &mut std::io::sink()).is_ok()
        {
            return Ok(obj.clone());
        }
        let obj = Object {
            blob_id,
            generation: id(),
            nonce,
            size: stamp.size,
            sha256,
            cipher_size: cipher_size(stamp.size)?,
            cipher_sha256: hex::encode(cipher.finalize()),
        };
        let dest = self.object_path(&obj.generation)?;
        stage.as_file().sync_all()?;
        persist_new(stage, &dest)?;
        self.verify_object(&obj, &mut std::io::sink())?;
        Ok(obj)
    }
    fn check_length(obj: &Object, actual: u64) -> Result<()> {
        ensure!(
            actual == obj.cipher_size && actual == cipher_size(obj.size)?,
            "INVALID_LENGTH"
        );
        Ok(())
    }
    fn check_header(obj: &Object, h: &[u8]) -> Result<()> {
        ensure!(
            h.len() == OBJECT_HEADER as usize && &h[..8] == MAGIC && h[8..] == obj.nonce,
            "INVALID_HEADER"
        );
        Ok(())
    }
    fn open_object_at(obj: &Object, path: &Path) -> Result<(File, [u8; 32], Stamp)> {
        let stamp = Stamp::at(path)?;
        Self::check_length(obj, stamp.size)?;
        let mut file = stamp.open(path)?;
        let mut h = [0; OBJECT_HEADER as usize];
        file.read_exact(&mut h)?;
        Self::check_header(obj, &h)?;
        Ok((file, h, stamp))
    }
    fn decrypt_block(&self, obj: &Object, index: u64, block: &[u8]) -> Result<Vec<u8>> {
        self.content
            .decrypt(&nonce_at(&obj.nonce, index), block)
            .map_err(|_| anyhow::anyhow!("INTEGRITY_FAILED"))
    }
    pub fn read_at(&self, obj: &Object, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.read_cipher_file_at(obj, &self.object_path(&obj.generation)?, offset, len)
    }
    pub fn read_cipher_file_at(
        &self,
        obj: &Object,
        path: &Path,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let stamp = Stamp::at(path)?;
        let mut f = stamp.open(path)?;
        let mut result =
            Zeroizing::new(
                self.read_cipher_range(obj, stamp.size, offset, len, |off, buf| {
                    f.seek(SeekFrom::Start(off))?;
                    f.read_exact(buf)?;
                    Ok(())
                })?,
            );
        stamp.check(path, &f)?;
        Ok(std::mem::take(&mut *result))
    }

    /// Read bytes for an object resolved from an authenticated point. The caller
    /// must pin the same generation and observed total on every transport read.
    /// No plaintext leaves this method until every requested block authenticates.
    pub fn read_cipher_range(
        &self,
        obj: &Object,
        observed_size: u64,
        offset: u64,
        len: usize,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        ensure!(len <= MAX_READ_BYTES, "REQUEST_TOO_LARGE");
        Self::check_length(obj, observed_size)?;
        let mut header = [0; OBJECT_HEADER as usize];
        if offset >= obj.size || len == 0 {
            read(0, &mut header)?;
            Self::check_header(obj, &header)?;
            return Ok(Vec::new());
        }
        let end = offset + (obj.size - offset).min(len as u64);
        let first = offset / BLOCK;
        let after = end.div_ceil(BLOCK);
        let block_start = |i| OBJECT_HEADER + i * (BLOCK + BLOCK_TAG);
        let cipher_end = if after == obj.size.div_ceil(BLOCK) {
            obj.cipher_size
        } else {
            block_start(after)
        };
        let cipher_start = if first == 0 { 0 } else { block_start(first) };
        let mut cipher = vec![0; (cipher_end - cipher_start) as usize];
        if first == 0 {
            // Coalesce the header and authentication blocks into one request.
            read(0, &mut cipher)?;
            Self::check_header(obj, &cipher[..OBJECT_HEADER as usize])?;
        } else {
            read(0, &mut header)?;
            Self::check_header(obj, &header)?;
            read(cipher_start, &mut cipher)?;
        }
        let mut result = Zeroizing::new(Vec::with_capacity((end - offset) as usize));
        for index in first..after {
            let start = index * BLOCK;
            let count = ((obj.size - start).min(BLOCK) + BLOCK_TAG) as usize;
            let pos = (block_start(index) - cipher_start) as usize;
            let bytes =
                Zeroizing::new(self.decrypt_block(obj, index, &cipher[pos..pos + count])?);
            result.extend_from_slice(
                &bytes[offset.saturating_sub(start) as usize..(end - start).min(BLOCK) as usize],
            );
        }
        Ok(std::mem::take(&mut *result))
    }
    fn verify_object(&self, obj: &Object, out: &mut impl Write) -> Result<()> {
        self.verify_object_at(obj, &self.object_path(&obj.generation)?, out)
    }
    pub fn verify_cipher_file(&self, obj: &Object, path: &Path) -> Result<()> {
        self.verify_object_at(obj, path, &mut std::io::sink())
    }
    fn verify_object_at(&self, obj: &Object, path: &Path, out: &mut impl Write) -> Result<()> {
        let (mut file, h, stamp) = Self::open_object_at(obj, path)?;
        let mut plain = Sha256::new();
        let mut cipher = Sha256::new();
        cipher.update(h);
        let mut buf = vec![0; (BLOCK + 16) as usize];
        for idx in 0..obj.size.div_ceil(BLOCK) {
            let count = (obj.size - idx * BLOCK).min(BLOCK) as usize + 16;
            file.read_exact(&mut buf[..count])?;
            cipher.update(&buf[..count]);
            let bytes = Zeroizing::new(self.decrypt_block(obj, idx, &buf[..count])?);
            plain.update(&bytes);
            out.write_all(&bytes)?;
        }
        let hash = plain.finalize();
        stamp.check(path, &file)?;
        ensure!(
            hex::encode(hash) == obj.sha256
                && self.blob(&hash) == obj.blob_id
                && hex::encode(cipher.finalize()) == obj.cipher_sha256,
            "INTEGRITY_FAILED"
        );
        Ok(())
    }
    pub fn inspect(&self, point: &str) -> Result<Point> {
        self.inspect_cipher_manifest(point, &self.point_path(point)?)
    }
    pub fn inspect_cipher_manifest(&self, point: &str, path: &Path) -> Result<Point> {
        uuid(point)?;
        let bytes = read_bounded(path, 40, 512 * 1024 * 1024, "INVALID_MANIFEST")?;
        self.decode_manifest(point, &bytes)
    }
    fn decode_manifest(&self, point: &str, bytes: &[u8]) -> Result<Point> {
        ensure!(bytes.len() >= 40, "INVALID_MANIFEST");
        if let Some(plan) = &self.replica {
            let expected = plan.point_digest(point)?;
            ensure!(digest(bytes) == expected, "REPLICA_MANIFEST_CHANGED");
        }
        let data = Zeroizing::new(
            self.metadata
                .decrypt(
                    XNonce::from_slice(&bytes[..24]),
                    Payload {
                        msg: &bytes[24..],
                        aad: &self.aad(point),
                    },
                )
                .map_err(|_| anyhow::anyhow!("MANIFEST_AUTH_FAILED"))?,
        );
        let p: Point = serde_json::from_slice(&data)?;
        ensure!(
            p.id == point && p.format == crate::protocol::VAULT_FORMAT && p.vault_id == self.id,
            "UNSUPPORTED_FORMAT"
        );
        let mut paths = BTreeSet::new();
        for e in &p.entries {
            uuid(&e.asset)?;
            uuid(&e.revision)?;
            ensure!(
                !e.paths.is_empty() && p.objects.contains_key(&e.blob_id),
                "MISSING_MAPPING"
            );
            for path in &e.paths {
                ensure!(
                    path.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                        && path.components().count() >= 2
                        && paths.insert(path),
                    "INVALID_LAYOUT"
                );
            }
        }
        for (k, obj) in &p.objects {
            uuid(&obj.generation)?;
            ensure!(
                k == &obj.blob_id
                    && obj.sha256.len() == 64
                    && obj.cipher_sha256.len() == 64
                    && obj.cipher_size == cipher_size(obj.size)?
                    && self.blob(&hex::decode(&obj.sha256)?) == *k,
                "INVALID_MAPPING"
            );
        }
        Ok(p)
    }
    fn point_ids(&self) -> Result<Vec<String>> {
        if let Some(plan) = &self.replica {
            return Ok(plan.points.keys().cloned().collect());
        }
        let mut list = vec![];
        for entry in fs::read_dir(safe_child(&self.root, Path::new("points"))?)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("bin") {
                continue;
            }
            let point = path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("INVALID_MANIFEST")?;
            if point.starts_with("probe-") {
                continue;
            }
            list.push(point.to_owned());
        }
        Ok(list)
    }
    pub fn list(&self) -> Result<Vec<Value>> {
        let mut list = self
            .point_ids()?
            .into_iter()
            .map(|point| self.point_summary(&point))
            .collect::<Result<Vec<_>>>()?;
        list.sort_by(|a, b| point_order(a).cmp(&point_order(b)));
        Ok(list)
    }
    fn point_summary(&self, point: &str) -> Result<Value> {
        let p = self.inspect(point)?;
        Ok(
            json!({"id":point,"parent":p.parent,"finished":p.finished,"assets":p.entries.len(),"objects":p.objects.len()}),
        )
    }
    #[cfg(feature = "catalog")]
    fn write_point(&self, point: &Point) -> Result<()> {
        self.write_point_to(point, &self.point_path(&point.id)?)
    }
    #[cfg(feature = "catalog")]
    fn write_point_to(&self, point: &Point, target: &Path) -> Result<()> {
        let bytes = Zeroizing::new(serde_json::to_vec(point)?);
        ensure!(bytes.len() + 40 <= 512 * 1024 * 1024, "MANIFEST_TOO_LARGE");
        let nonce = random::<24>();
        let data = self
            .metadata
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &bytes,
                    aad: &self.aad(&point.id),
                },
            )
            .map_err(|_| anyhow::anyhow!("ENCRYPT_FAILED"))?;
        publish(target, |f| {
            f.write_all(&nonce)?;
            f.write_all(&data)?;
            Ok(())
        })
    }
    pub fn verify(&self, point: &str) -> Result<Value> {
        let p = self.inspect(point)?;
        let mut errors = vec![];
        for obj in p.objects.values() {
            if let Err(e) = self.verify_object(obj, &mut std::io::sink()) {
                errors.push(json!({"generation":obj.generation,"error":e.to_string()}));
            }
        }
        Ok(
            json!({"point":point,"assets":p.entries.len(),"objects":p.objects.len(),"verified":errors.is_empty(),"errors":errors}),
        )
    }
    pub fn restore(&self, point: &str, out: &Path, expand: bool) -> Result<Value> {
        let dest = platform::canonical(out)?;
        #[cfg(windows)]
        ensure!(
            platform::private_access(&dest, true)?,
            "INSECURE_WINDOWS_ACL"
        );
        ensure!(
            !dest.starts_with(&self.root)
                && !self.root.starts_with(&dest)
                && fs::read_dir(&dest)?.next().is_none(),
            "EMPTY_DESTINATION_REQUIRED"
        );
        let p = self.inspect(point)?;
        let report = self.verify(point)?;
        ensure!(report["verified"] == true, "INCOMPLETE_BACKUP {report}");
        #[cfg(windows)]
        ensure!(
            expand || p.entries.iter().all(|entry| entry.paths.len() <= 1),
            "EXPAND_LINKS_REQUIRED"
        );
        // Never link to object storage or across distinct logical assets.
        let mut links = 0;
        let mut copies = 0;
        for entry in &p.entries {
            let obj = &p.objects[&entry.blob_id];
            let mut first = None;
            for path in &entry.paths {
                let target = safe_child(&dest, path)?;
                private_dir(target.parent().context("INVALID_LAYOUT")?)?;
                if let Some(src) = &first
                    && !expand
                {
                    fs::hard_link(src, &target).context("HARDLINK_UNAVAILABLE")?;
                    links += 1;
                } else {
                    publish(&target, |out| self.verify_object(obj, out))?;
                    copies += 1;
                    first = Some(target);
                }
            }
        }
        publish(&dest.join("pfs-catalog.json"), |f| {
            Ok(serde_json::to_writer_pretty(f, &p)?)
        })?;
        Ok(json!({"point":point,"copies":copies,"links":links,"expanded":expand,"verified":true}))
    }
}

fn point_order(point: &Value) -> (Option<i64>, Option<&str>) {
    (point["finished"].as_i64(), point["id"].as_str())
}

fn read_bounded(path: &Path, min: u64, max: u64, error: &'static str) -> Result<Vec<u8>> {
    let m = Stamp::at(path)?;
    ensure!((min..=max).contains(&m.size), "{error}");
    let mut file = m.open(path)?;
    let mut bytes = vec![0; m.size as usize];
    file.read_exact(&mut bytes)?;
    m.check(path, &file)?;
    Ok(bytes)
}

#[cfg(feature = "catalog")]
impl Catalog {
    pub fn guard_key(&self, key: &Path) -> Result<()> {
        let key = key
            .parent()
            .context("INVALID_KEY_LOCATION")?
            .canonicalize()?
            .join(key.file_name().context("INVALID_KEY_LOCATION")?);
        for source in self.sources()? {
            ensure!(!key.starts_with(&source.path), "KEY_IN_SOURCE");
        }
        Ok(())
    }
    /// Capture an explicit root. Other sources, local authorization paths and credentials stay private.
    pub fn capture(&self, root: &str, vault: &Vault) -> Result<Value> {
        self.guard_output(&vault.root)?;
        let _writer = vault.writer_lock()?;
        let source = self
            .sources()?
            .into_iter()
            .find(|r| r.id == root && r.status == "online")
            .context("SOURCE_OFFLINE")?;
        ensure!(
            platform::identity_at(&source.path)? == source.identity,
            "ROOT_CHANGED"
        );
        let started = now();
        let history = vault.list()?;
        let parent = history
            .last()
            .and_then(|v| v["id"].as_str())
            .map(str::to_owned);
        let previous = parent.as_deref().map(|p| vault.inspect(p)).transpose()?;
        let mut known = previous
            .as_ref()
            .map(|p| p.objects.clone())
            .unwrap_or_default();
        let mut old = BTreeMap::new();
        if let Some(p) = &previous {
            for e in &p.entries {
                old.insert(&e.asset, e);
            }
        }
        let mut objects = BTreeMap::new();
        let mut entries = vec![];
        let filter = Filter {
            root: Some(root.to_owned()),
            ..Default::default()
        };
        let selected = self.selected(&filter)?;
        ensure!(!selected.is_empty(), "EMPTY_SOURCE");
        let mut sets = self.collections()?;
        sets.retain(|s| {
            s["rule"].is_null() || s["rule"]["root"].is_null() || s["rule"]["root"] == root
        });
        for item in selected {
            let path = Path::new(&item.path);
            let stamp = self.db.query_row(
                "SELECT identity,size,stamp,links,modified FROM files WHERE id=?",
                [&item.id],
                |r| row_stamp(r, 0),
            )?;
            let details = self.details(&item.id, Some(root))?;
            let mut paths = vec![];
            for name in details["paths"].as_array().context("MISSING_PATHS")? {
                let p = Path::new(name.as_str().context("INVALID_PATH")?);
                ensure!(
                    Stamp::at(p)? == stamp && p.canonicalize()? == p,
                    "STALE_PLAN"
                );
                let relative = p.strip_prefix(&source.path)?;
                let mut portable = String::from("files");
                for part in relative.components() {
                    let std::path::Component::Normal(name) = part else {
                        anyhow::bail!("INVALID_LAYOUT");
                    };
                    portable.push('/');
                    portable.push_str(name.to_str().context("INVALID_LAYOUT")?);
                }
                paths.push(PathBuf::from(portable));
            }
            let obj = vault.encrypt_file(path, &stamp, &known)?;
            let blob_id = obj.blob_id.clone();
            let revision = old
                .get(&item.id)
                .filter(|e| e.blob_id == blob_id)
                .map(|e| e.revision.clone())
                .unwrap_or_else(id);
            known.insert(blob_id.clone(), obj.clone());
            objects.insert(blob_id.clone(), obj);
            entries.push(Entry{asset:item.id,revision,paths,blob_id,facts:json!({"kind":item.kind,"date":item.date,"source":item.date_source,"place":item.place,"note":item.note,"pinned":item.pinned,"sets":details["sets"]})});
        }
        let point = Point {
            format: crate::protocol::VAULT_FORMAT,
            vault_id: vault.id.clone(),
            id: id(),
            parent,
            started,
            finished: now(),
            entries,
            objects,
            catalog: json!({"source_id":source.id,"sets":sets,"consistency":"per_file","catalog_rev":self.revision()?}),
        };
        vault.write_point(&point)?;
        let report = vault.verify(&point.id)?;
        if report["verified"] != true {
            anyhow::bail!("INCOMPLETE_BACKUP {report}");
        }
        Ok(report)
    }
}
