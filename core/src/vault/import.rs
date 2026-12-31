//! Idempotent single-file imports. The immutable intent holds stable identities,
//! while an authenticated point and full object readback prove local completion.
use super::*;
use uuid::Uuid;

const FORMAT: u32 = 1;
const DIRECTORY: &str = "staging/import";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSpec {
    pub op_id: Uuid,
    /// Opaque, stable source item identity. Do not pass a URI or credentials.
    pub source_id: Uuid,
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImportReceipt {
    pub format: u32,
    pub op_id: Uuid,
    pub request_digest: String,
    pub sha256: String,
    pub size: u64,
    pub point: String,
    pub asset: String,
    pub revision: String,
    pub status: ImportStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImportStatus {
    AcceptedLocal,
    CommittedLocal,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    format: u32,
    op_id: Uuid,
    request_digest: String,
    point: String,
    asset: String,
    revision: String,
    started: i64,
}

#[derive(Default)]
struct History {
    latest: Option<(i64, String)>,
    recovered: Option<Intent>,
    matching: BTreeMap<String, Object>,
}

impl ImportSpec {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.op_id.is_nil() && !self.source_id.is_nil(),
            "INVALID_IMPORT_ID"
        );
        ensure!(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "INVALID_IMPORT_SOURCE_DIGEST"
        );
        let name = &self.name;
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !name.is_empty()
                && name.len() <= 255
                && !name.ends_with(['.', ' '])
                && !name
                    .chars()
                    .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !["COM", "LPT"]
                    .iter()
                    .any(
                        |prefix| stem.strip_prefix(prefix).is_some_and(|tail| matches!(
                            tail,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        ))
                    ),
            "INVALID_IMPORT_NAME"
        );
        cipher_size(self.size)?;
        Ok(())
    }

    fn fingerprint(&self, vault: &str) -> Result<String> {
        self.validate()?;
        Ok(digest(serde_json::to_vec(&(
            "managed-copy",
            FORMAT,
            vault,
            self,
        ))?))
    }

    fn layout(&self, asset: &str) -> PathBuf {
        PathBuf::from(format!("files/import/{asset}/{}", self.name))
    }
}

impl Intent {
    fn receipt(&self, spec: &ImportSpec, status: ImportStatus) -> ImportReceipt {
        ImportReceipt {
            format: FORMAT,
            op_id: spec.op_id,
            request_digest: self.request_digest.clone(),
            sha256: spec.sha256.clone(),
            size: spec.size,
            point: self.point.clone(),
            asset: self.asset.clone(),
            revision: self.revision.clone(),
            status,
        }
    }

    fn catalog(&self, spec: &ImportSpec) -> Value {
        json!({"kind":"managed_import","format":FORMAT,"op_id":self.op_id,
               "request_digest":self.request_digest,"source_id":spec.source_id})
    }
}

impl Vault {
    fn prepared_path(&self, op_id: Uuid) -> Result<PathBuf> {
        safe_child(&self.root, Path::new(&format!("{DIRECTORY}/{op_id}.ready")))
    }

    fn intent_path(&self, op_id: Uuid) -> Result<PathBuf> {
        safe_child(&self.root, Path::new(&format!("{DIRECTORY}/{op_id}.bin")))
    }

    fn intent_aad(&self, op_id: Uuid) -> Vec<u8> {
        format!("pfs/v1/{}/import-intent/{op_id}", self.id).into_bytes()
    }

    fn read_intent(&self, spec: &ImportSpec, fingerprint: &str) -> Result<Option<Intent>> {
        let path = self.intent_path(spec.op_id)?;
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = read_bounded(&path, 40, 4096, "INVALID_IMPORT_INTENT")?;
        let plain = Zeroizing::new(
            self.metadata
                .decrypt(
                    XNonce::from_slice(&bytes[..24]),
                    Payload {
                        msg: &bytes[24..],
                        aad: &self.intent_aad(spec.op_id),
                    },
                )
                .map_err(|_| anyhow::anyhow!("IMPORT_INTENT_AUTH_FAILED"))?,
        );
        let intent: Intent = serde_json::from_slice(&plain)?;
        ensure!(
            intent.format == FORMAT && intent.op_id == spec.op_id,
            "INVALID_IMPORT_INTENT"
        );
        ensure!(intent.request_digest == fingerprint, "IMPORT_ID_REUSED");
        for id in [&intent.point, &intent.asset, &intent.revision] {
            uuid(id)?;
        }
        Ok(Some(intent))
    }

    fn write_intent(&self, intent: &Intent) -> Result<()> {
        let directory = safe_child(&self.root, Path::new(DIRECTORY))?;
        private_dir(&directory)?;
        ensure!(
            platform::private_access(&directory, true)?,
            "UNSAFE_IMPORT_DIRECTORY"
        );
        #[cfg(unix)]
        platform::sync_dir(&safe_child(&self.root, Path::new("staging"))?)?;
        let plain = Zeroizing::new(serde_json::to_vec(intent)?);
        let nonce = random::<24>();
        let sealed = self
            .metadata
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: &self.intent_aad(intent.op_id),
                },
            )
            .map_err(|_| anyhow::anyhow!("IMPORT_INTENT_ENCRYPT_FAILED"))?;
        publish(&self.intent_path(intent.op_id)?, |file| {
            file.write_all(&nonce)?;
            file.write_all(&sealed)?;
            Ok(())
        })
    }

    fn completed_import(&self, spec: &ImportSpec, intent: &Intent) -> Result<bool> {
        let path = self.point_path(&intent.point)?;
        if !path.try_exists()? {
            return Ok(false);
        }
        let bytes = read_bounded(&path, 40, 16 * 1024, "INVALID_IMPORT_MANIFEST")?;
        let prepared = self.prepared_path(spec.op_id)?;
        if prepared.try_exists()? {
            ensure!(
                read_bounded(&prepared, 40, 16 * 1024, "INVALID_IMPORT_MANIFEST")? == bytes,
                "IMPORT_POINT_CHANGED"
            );
        }
        let point = self.decode_manifest(&intent.point, &bytes)?;
        self.verify_import(spec, intent, &point)?;
        Ok(true)
    }

    fn verify_import(&self, spec: &ImportSpec, intent: &Intent, point: &Point) -> Result<()> {
        ensure!(
            point.catalog == intent.catalog(spec) && point.started == intent.started,
            "IMPORT_POINT_MISMATCH"
        );
        let [entry] = point.entries.as_slice() else {
            anyhow::bail!("IMPORT_POINT_MISMATCH");
        };
        ensure!(
            entry.asset == intent.asset
                && entry.revision == intent.revision
                && entry.paths == [spec.layout(&intent.asset)]
                && point.objects.len() == 1,
            "IMPORT_POINT_MISMATCH"
        );
        let object = &point.objects[&entry.blob_id];
        ensure!(
            object.size == spec.size && object.sha256 == spec.sha256,
            "IMPORT_POINT_MISMATCH"
        );
        self.verify_object(object, &mut std::io::sink())
    }

    // The prepared manifest is a frozen ciphertext, never re-encrypted on
    // retry. Install it last so a reader can never see an incomplete point.
    fn install_prepared(&self, spec: &ImportSpec, intent: &Intent) -> Result<ImportReceipt> {
        let prepared = self.prepared_path(spec.op_id)?;
        let bytes = read_bounded(&prepared, 40, 16 * 1024, "INVALID_IMPORT_MANIFEST")?;
        let point = self.decode_manifest(&intent.point, &bytes)?;
        self.verify_import(spec, intent, &point)?;
        publish(&self.point_path(&intent.point)?, |out| {
            Ok(out.write_all(&bytes)?)
        })?;
        ensure!(self.completed_import(spec, intent)?, "INCOMPLETE_BACKUP");
        Ok(intent.receipt(spec, ImportStatus::CommittedLocal))
    }

    /// Look up a durable request. Completion always requires authenticating
    /// the point and reading all of its content, including on a retry.
    pub fn import_status(&self, spec: &ImportSpec) -> Result<Option<ImportReceipt>> {
        let fingerprint = spec.fingerprint(&self.id)?;
        let intent = match self.read_intent(spec, &fingerprint)? {
            Some(intent) => Some(intent),
            None => self.import_history(spec, &fingerprint)?.recovered,
        };
        intent
            .map(|intent| {
                let status = if self.completed_import(spec, &intent)? {
                    ImportStatus::CommittedLocal
                } else {
                    ImportStatus::AcceptedLocal
                };
                Ok(intent.receipt(spec, status))
            })
            .transpose()
    }

    // A fetched vault has no local staging records. Recover idempotency
    // from authenticated manifests, and look for reusable generations in
    // the same pass. Avoid retaining all historical manifests in memory.
    fn import_history(&self, spec: &ImportSpec, fingerprint: &str) -> Result<History> {
        let mut history = History::default();
        let blob = self.blob(&hex::decode(&spec.sha256)?);
        for id in self.point_ids()? {
            let mut point = self.inspect(&id)?;
            let order = (point.finished, id.clone());
            if history.latest.as_ref().is_none_or(|last| last < &order) {
                history.latest = Some(order);
            }
            if point.catalog["kind"] == "managed_import"
                && point.catalog["op_id"] == json!(spec.op_id)
            {
                ensure!(history.recovered.is_none(), "AMBIGUOUS_IMPORT");
                ensure!(
                    point.catalog["request_digest"] == fingerprint,
                    "IMPORT_ID_REUSED"
                );
                let [entry] = point.entries.as_slice() else {
                    anyhow::bail!("IMPORT_POINT_MISMATCH");
                };
                history.recovered = Some(Intent {
                    format: FORMAT,
                    op_id: spec.op_id,
                    request_digest: fingerprint.to_owned(),
                    point: id,
                    asset: entry.asset.clone(),
                    revision: entry.revision.clone(),
                    started: point.started,
                });
            }
            if let Some(object) = point.objects.remove(&blob) {
                history.matching.insert(object.generation.clone(), object);
            }
        }
        Ok(history)
    }
}

impl Catalog {
    /// Copy one frozen file to the vault. A completed retry does not need
    /// the source to be online. Local completion does not grant a remote receipt.
    pub fn import_file(
        &self,
        vault: &Vault,
        spec: &ImportSpec,
        source_path: &Path,
    ) -> Result<ImportReceipt> {
        self.guard_output(&vault.root)?;
        let fingerprint = spec.fingerprint(&vault.id)?;
        let _writer = vault.writer_lock()?;
        let existing = vault.read_intent(spec, &fingerprint)?;
        if let Some(intent) = &existing {
            if vault.completed_import(spec, intent)? {
                return Ok(intent.receipt(spec, ImportStatus::CommittedLocal));
            }
            if vault.prepared_path(spec.op_id)?.try_exists()? {
                return vault.install_prepared(spec, intent);
            }
        }
        let history = vault.import_history(spec, &fingerprint)?;
        if let Some(intent) = history.recovered {
            ensure!(existing.is_none(), "AMBIGUOUS_IMPORT");
            ensure!(vault.completed_import(spec, &intent)?, "INCOMPLETE_BACKUP");
            vault.write_intent(&intent)?;
            return Ok(intent.receipt(spec, ImportStatus::CommittedLocal));
        }
        ensure!(
            !vault.prepared_path(spec.op_id)?.try_exists()?,
            "IMPORT_INTENT_MISSING"
        );

        let stamp = Stamp::at(source_path)?;
        let source = platform::canonical(source_path)?;
        ensure!(
            !source.starts_with(&vault.root) && !source.starts_with(&self.home),
            "SOURCE_OVERLAP"
        );
        ensure!(
            stamp.key != *vault.key_identity.as_ref().context("READ_ONLY_KEY")?,
            "KEY_IN_SOURCE"
        );
        ensure!(stamp.size == spec.size, "IMPORT_SOURCE_CHANGED");
        stamp.open(&source)?;

        let intent = match existing {
            Some(intent) => intent,
            None => {
                let intent = Intent {
                    format: FORMAT,
                    op_id: spec.op_id,
                    request_digest: fingerprint,
                    point: id(),
                    asset: id(),
                    revision: id(),
                    started: now(),
                };
                vault.write_intent(&intent)?;
                intent
            }
        };

        let parent = history.latest.map(|(_, id)| id);
        let candidate = history
            .matching
            .into_values()
            .find(|obj| vault.verify_object(obj, &mut std::io::sink()).is_ok());
        let object = if let Some(object) = candidate {
            let mut reader = stamp.open(&source)?;
            let (size, sha256) = full_hash((&mut reader).take(stamp.size), || Ok(()))?;
            stamp.check(&source, &reader)?;
            ensure!(
                size == spec.size && sha256 == spec.sha256,
                "IMPORT_SOURCE_CHANGED"
            );
            object
        } else {
            vault.encrypt_frozen(&source, &stamp, &BTreeMap::new(), Some(&spec.sha256))?
        };
        let point = Point {
            format: crate::protocol::VAULT_FORMAT,
            vault_id: vault.id.clone(),
            id: intent.point.clone(),
            parent,
            started: intent.started,
            finished: now(),
            entries: vec![Entry {
                asset: intent.asset.clone(),
                revision: intent.revision.clone(),
                paths: vec![spec.layout(&intent.asset)],
                blob_id: object.blob_id.clone(),
                facts: json!({"imported":true}),
            }],
            objects: BTreeMap::from([(object.blob_id.clone(), object)]),
            catalog: intent.catalog(spec),
        };
        vault.write_point_to(&point, &vault.prepared_path(spec.op_id)?)?;
        vault.install_prepared(spec, &intent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        base: PathBuf,
        catalog: Catalog,
        vault: Vault,
        source: PathBuf,
        spec: ImportSpec,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let base = private_dir(&dir.path().join("private"))?;
            let catalog = Catalog::open(&base.join("catalog"))?;
            let vault = Vault::init(&private_dir(&base.join("vault"))?, &base.join("key"))?;
            let source = base.join("source");
            let content = b"independent managed import";
            fs::write(&source, content)?;
            let spec = ImportSpec {
                op_id: Uuid::new_v4(),
                source_id: Uuid::new_v4(),
                name: "测试.bin".to_owned(),
                sha256: digest(content),
                size: content.len() as u64,
            };
            Ok(Self {
                _dir: dir,
                base,
                catalog,
                vault,
                source,
                spec,
            })
        }

        fn import(&self, spec: &ImportSpec) -> Result<ImportReceipt> {
            self.catalog.import_file(&self.vault, spec, &self.source)
        }

        fn object(&self, receipt: &ImportReceipt) -> Result<Object> {
            let point = self.vault.inspect(&receipt.point)?;
            Ok(point.objects[&point.entries[0].blob_id].clone())
        }
    }

    #[test]
    fn prepared_manifest_restarts_offline_and_fetched_points_preserve_identity() -> Result<()> {
        let f = Fixture::new()?;
        let receipt = f.import(&f.spec)?;
        let manifest = f.vault.point_path(&receipt.point)?;
        let exact = fs::read(&manifest)?;
        fs::remove_file(&manifest)?;
        fs::remove_file(&f.source)?;
        assert_eq!(
            f.vault.import_status(&f.spec)?.unwrap().status,
            ImportStatus::AcceptedLocal
        );
        assert_eq!(f.import(&f.spec)?, receipt);
        assert_eq!(fs::read(&manifest)?, exact);
        fs::remove_file(f.vault.intent_path(f.spec.op_id)?)?;
        fs::remove_file(f.vault.prepared_path(f.spec.op_id)?)?;
        assert_eq!(f.vault.import_status(&f.spec)?, Some(receipt.clone()));
        assert_eq!(f.import(&f.spec)?, receipt);
        assert_eq!(f.vault.list()?.len(), 1);
        let intent = f.vault.intent_path(f.spec.op_id)?;
        let mut damaged = fs::read(&intent)?;
        damaged[40] ^= 1;
        fs::write(intent, damaged)?;
        assert_eq!(
            f.import(&f.spec).unwrap_err().to_string(),
            "IMPORT_INTENT_AUTH_FAILED"
        );
        Ok(())
    }

    #[test]
    fn frozen_import_retry_and_detached_restore() -> Result<()> {
        let f = Fixture::new()?;
        assert!(f.vault.import_status(&f.spec)?.is_none());
        let first = f.import(&f.spec)?;
        assert_eq!(first.status, ImportStatus::CommittedLocal);
        let mut second = f.spec.clone();
        second.op_id = Uuid::new_v4();
        let second = f.import(&second)?;
        assert_ne!(first.asset, second.asset);
        assert_ne!(first.revision, second.revision);
        assert_ne!(first.point, second.point);
        assert_eq!(f.object(&first)?, f.object(&second)?);
        assert_eq!(fs::read_dir(f.vault.root.join("objects"))?.count(), 1);

        fs::rename(&f.source, f.base.join("source-offline"))?;
        let reopened = Vault::open(&f.vault.root, &f.base.join("key"))?;
        assert_eq!(reopened.import_status(&f.spec)?, Some(first.clone()));
        assert_eq!(f.catalog.import_file(&reopened, &f.spec, &f.source)?, first);
        let mut conflict = f.spec.clone();
        conflict.source_id = Uuid::new_v4();
        assert_eq!(
            f.import(&conflict).unwrap_err().to_string(),
            "IMPORT_ID_REUSED"
        );

        let export = private_dir(&f.base.join("export"))?;
        reopened.restore(&first.point, &export, true)?;
        assert_eq!(
            fs::read(export.join(f.spec.layout(&first.asset)))?,
            fs::read(f.base.join("source-offline"))?
        );
        assert_eq!(reopened.list()?.len(), 2);
        Ok(())
    }

    #[test]
    fn failed_content_check_can_resume_same_intent() -> Result<()> {
        let f = Fixture::new()?;
        let correct = fs::read(&f.source)?;
        fs::write(&f.source, vec![1; correct.len()])?;
        assert_eq!(
            f.import(&f.spec).unwrap_err().to_string(),
            "IMPORT_SOURCE_CHANGED"
        );
        assert!(f.vault.list()?.is_empty());
        assert_eq!(fs::read_dir(f.vault.root.join("objects"))?.count(), 0);
        let pending = f.vault.import_status(&f.spec)?.unwrap();
        assert_eq!(pending.status, ImportStatus::AcceptedLocal);
        fs::write(&f.source, correct)?;
        let done = f.import(&f.spec)?;
        assert_eq!(
            done,
            ImportReceipt {
                status: ImportStatus::CommittedLocal,
                ..pending
            }
        );
        Ok(())
    }

    #[test]
    fn damaged_generation_is_never_reused_or_reported_complete() -> Result<()> {
        let f = Fixture::new()?;
        let first = f.import(&f.spec)?;
        let initial = f.object(&first)?;
        let path = f.vault.object_path(&initial.generation)?;
        let mut bytes = fs::read(&path)?;
        bytes[32] ^= 1;
        fs::write(path, bytes)?;
        assert!(f.vault.import_status(&f.spec).is_err());
        assert!(f.import(&f.spec).is_err());

        let mut new = f.spec.clone();
        new.op_id = Uuid::new_v4();
        let repaired = f.import(&new)?;
        let newer = f.object(&repaired)?;
        assert_ne!(initial.generation, newer.generation);
        assert_eq!(initial.blob_id, newer.blob_id);
        assert_eq!(f.vault.list()?.len(), 2);
        assert!(f.vault.import_status(&f.spec).is_err());
        Ok(())
    }

    #[test]
    fn shared_writer_gate_and_private_import_state() -> Result<()> {
        let f = Fixture::new()?;
        let lock = f.vault.writer_lock()?;
        assert_eq!(f.import(&f.spec).unwrap_err().to_string(), "VAULT_BUSY");
        assert_eq!(
            f.catalog
                .capture("unused", &f.vault)
                .unwrap_err()
                .to_string(),
            "VAULT_BUSY"
        );
        drop(lock);

        let mut unsafe_name = f.spec.clone();
        unsafe_name.name = "COM¹.txt".to_owned();
        assert_eq!(
            f.import(&unsafe_name).unwrap_err().to_string(),
            "INVALID_IMPORT_NAME"
        );
        assert!(f.vault.import_status(&f.spec)?.is_none());

        let mut key_import = f.spec.clone();
        key_import.size = 130;
        assert_eq!(
            f.catalog
                .import_file(&f.vault, &key_import, &f.base.join("key"))
                .unwrap_err()
                .to_string(),
            "KEY_IN_SOURCE"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&f.base, f.vault.root.join(DIRECTORY))?;
            assert_eq!(f.import(&f.spec).unwrap_err().to_string(), "LINK_BLOCKED");
        }
        Ok(())
    }
}
