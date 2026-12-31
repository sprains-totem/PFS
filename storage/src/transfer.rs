//! The coordinator validates encrypted bytes. Providers see only file descriptors/paths and object keys.
use super::*;
use pfs_core::{
    private_dir,
    vault::{Point, REPLICA_COMPLETE, REPLICA_INTENT, Vault},
};

pub(super) const HEADER: &str = "vault.meta.json";
pub(super) const POINTS: &str = "points/";
pub(super) const MANIFEST_MAX: u64 = 512 * 1024 * 1024;
const TICKET_SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Ticket {
    schema: u32,
    plugin_api: u32,
    scope: String,
    header: String,
    manifest: String,
}

struct Watch(PathBuf);
impl Watch {
    fn open(root: &Path, instance: &str, point: &str, ticket: &Ticket) -> Result<Self> {
        let ident = digest(serde_json::to_vec(&(instance, point))?);
        let dir = private_dir(&safe_child(
            root,
            Path::new(&format!("staging/transfer/{ident}")),
        )?)?;
        // Ensure the full staging path survives before any remote request.
        for dir in dir.ancestors().take(4) {
            pfs_core::platform::sync_dir(dir)?;
        }
        let path = safe_child(&dir, Path::new("ticket.json"))?;
        if !path.try_exists()? {
            let result = publish(&path, |f| Ok(serde_json::to_writer(f, ticket)?));
            if !already_exists(&result) {
                result?;
            }
        }
        let stamp = pfs_core::Stamp::at(&path)?;
        ensure!(stamp.size <= 4096, "INVALID_TICKET");
        let on_disk: Ticket = serde_json::from_reader(stamp.open(&path)?.take(4096))?;
        ensure!(on_disk == *ticket, "TRANSFER_BINDING_CHANGED");
        Ok(Self(dir))
    }
    fn record(&self, v: &Value) -> Result<()> {
        publish(&self.0.join(format!("{}.json", id())), |f| {
            Ok(serde_json::to_writer(f, v)?)
        })
    }
}

#[derive(Serialize, Default)]
struct Publication {
    verified: bool,
    attempted: Vec<String>,
    created: usize,
    point: String,
    instance: String,
    binding: String,
    vault: String,
    stage: &'static str,
    capabilities: Option<Capabilities>,
    error: Option<String>,
}

pub(super) struct PreparedPoint {
    root: PathBuf,
    pub(super) vault: Vault,
    pub(super) manifest_key: String,
    manifest: tempfile::NamedTempFile,
    pub(super) plan: Point,
    header: tempfile::NamedTempFile,
    pub(super) header_hash: String,
    pub(super) manifest_hash: String,
}

pub(super) struct TrustedPoint {
    pub(super) vault: Vault,
    pub(super) plan: Point,
    header: tempfile::NamedTempFile,
    manifest: tempfile::NamedTempFile,
}
impl TrustedPoint {
    pub(super) fn header_digest(&self) -> Result<String> {
        hash_path(self.header.path())
    }
    pub(super) fn manifest_digest(&self) -> Result<String> {
        hash_path(self.manifest.path())
    }
    pub(super) fn manifest_size(&self) -> Result<u64> {
        Ok(self.manifest.as_file().metadata()?.len())
    }
}

pub(super) fn open_point(
    store: &dyn Store,
    key: &Path,
    point: &str,
    expected: Option<&ReplicaPlan>,
    pin: Option<&RecoveryPin>,
) -> Result<TrustedPoint> {
    ensure!(pfs_core::vault::canonical_id(point), "INVALID_ID");
    let replica = replicate::require_readable(store)?;
    if let Some(expected) = expected {
        ensure!(replica.as_ref() == Some(expected), "REPLICA_PLAN_CHANGED");
    }
    if let Some(pin) = pin {
        pin.check_store(store, point)?;
    } else if let Some(plan) = &replica {
        plan.point_digest(point)?;
    } else {
        ensure!(
            !exists(store, pfs_core::vault::PUBLISH_OWNER)?,
            "RECOVERY_PIN_REQUIRED"
        );
    }
    let header = download(store, HEADER, 4096)?;
    let manifest = download(store, &format!("{POINTS}{point}.bin"), MANIFEST_MAX)?;
    if let Some(pin) = pin {
        pin.check_bytes(header.path(), manifest.path())?;
    } else {
        replicate::check_read_pin(replica.as_ref(), point, header.path(), manifest.path())?;
    }
    let staged = tempfile::tempdir()?;
    let anchored = staged.path().canonicalize()?;
    fs::copy(header.path(), anchored.join(HEADER))?;
    let vault = Vault::open(&anchored, key)?;
    let plan = vault.inspect_cipher_manifest(point, manifest.path())?;
    Ok(TrustedPoint {
        vault,
        plan,
        header,
        manifest,
    })
}

impl PreparedPoint {
    pub(super) fn open(root: &Path, key: &Path, point: &str) -> Result<Self> {
        let root = root.canonicalize()?;
        let vault = Vault::open(&root, key)?;
        ensure!(pfs_core::vault::canonical_id(point), "INVALID_ID");
        let manifest_key = format!("{POINTS}{point}.bin");
        validate(&manifest_key)?;
        let manifest = freeze(&root, &manifest_key, MANIFEST_MAX)?;
        let plan = vault.inspect_cipher_manifest(point, manifest.path())?;
        let header = freeze(&root, HEADER, 4096)?;
        // Anchor the encrypted manifest to the exact format header we are about to send.
        let frozen_root = tempfile::tempdir()?;
        let anchored = frozen_root.path().canonicalize()?;
        fs::copy(header.path(), anchored.join(HEADER))?;
        let anchored_vault = Vault::open(&anchored, key)?;
        ensure!(
            anchored_vault.vault_id() == vault.vault_id(),
            "SOURCE_CHANGED"
        );
        let header_hash = hash_path(header.path())?;
        let manifest_hash = hash_path(manifest.path())?;
        Ok(Self {
            root,
            vault,
            manifest_key,
            manifest,
            plan,
            header,
            header_hash,
            manifest_hash,
        })
    }
}

impl Session {
    /// Fresh active probe in this exact session. No capability file can authorize publication.
    pub fn publish_point(
        &self,
        root: &Path,
        key: &Path,
        point: &str,
        allow_initialize: bool,
    ) -> Result<Value> {
        ensure!(
            pfs_core::platform::DURABLE_STORAGE_WRITES,
            "UNSUPPORTED_STORAGE_WRITE"
        );
        let store = self.store.as_ref();
        ensure!(
            !exists(store, REPLICA_INTENT)? && !exists(store, REPLICA_COMPLETE)?,
            "READ_ONLY_REPLICA"
        );
        role::require_unmanaged(store)?;
        self.publish_prepared(PreparedPoint::open(root, key, point)?, allow_initialize)
    }

    pub(super) fn publish_prepared(
        &self,
        prepared: PreparedPoint,
        allow_initialize: bool,
    ) -> Result<Value> {
        let store = self.store.as_ref();
        let PreparedPoint {
            root,
            vault,
            manifest_key,
            manifest,
            plan,
            header,
            header_hash: head_hash,
            manifest_hash,
        } = prepared;
        let point = plan.id.as_str();
        let mut report = Publication {
            stage: "check_target",
            point: point.into(),
            instance: store.binding().instance.clone(),
            binding: store.binding().fingerprint()?,
            vault: vault.vault_id().into(),
            ..Publication::default()
        };
        let result = (|| -> Result<()> {
            let watch = Watch::open(
                &root,
                &report.instance,
                point,
                &Ticket {
                    schema: TICKET_SCHEMA,
                    plugin_api: API,
                    scope: store.scope()?,
                    header: head_hash.clone(),
                    manifest: manifest_hash.clone(),
                },
            )?;
            match store.stat(HEADER) {
                Ok(_) => {
                    check_readback(store, HEADER, &head_hash).context("TARGET_VAULT_MISMATCH")?
                }
                Err(e) if e.to_string() == "NOT_FOUND" && allow_initialize => {
                    ensure!(
                        store
                            .list(POINTS, 100)?
                            .iter()
                            .all(|k| !k.ends_with(".bin") || k.starts_with("points/probe-")),
                        "TARGET_HAS_UNIDENTIFIED_COMMITS"
                    );
                }
                Err(e) if e.to_string() == "NOT_FOUND" => bail!("INITIALIZATION_REQUIRED"),
                Err(e) => return Err(e),
            }
            report.stage = "probe";
            report.capabilities = Some(probe(store, Some(POINTS))?);
            ensure!(
                report.capabilities.as_ref().unwrap().can_publish,
                "PUBLISH_DISABLED"
            );
            report.stage = "header";
            ship(
                store,
                HEADER,
                header.path(),
                |p| {
                    ensure!(hash_path(p)? == head_hash, "TARGET_VAULT_MISMATCH");
                    Ok(())
                },
                &mut report,
                &watch,
            )?;
            report.stage = "objects";
            for obj in plan.objects.values() {
                let name = format!("objects/{}.bin", obj.generation);
                if exists(store, &name)? {
                    let copy = download(store, &name, obj.cipher_size)?;
                    vault.verify_cipher_file(obj, copy.path())?;
                    continue;
                }
                let input = freeze(&root, &name, obj.cipher_size)?;
                vault.verify_cipher_file(obj, input.path())?;
                ship(
                    store,
                    &name,
                    input.path(),
                    |p| vault.verify_cipher_file(obj, p),
                    &mut report,
                    &watch,
                )?;
            }
            report.stage = "manifest";
            ship(
                store,
                &manifest_key,
                manifest.path(),
                |p| {
                    ensure!(hash_path(p)? == manifest_hash, "TARGET_MANIFEST_MISMATCH");
                    vault.inspect_cipher_manifest(point, p)?;
                    Ok(())
                },
                &mut report,
                &watch,
            )?;
            report.stage = "discover";
            ensure!(
                store.list(POINTS, 100)?.contains(&manifest_key),
                "COMMIT_DISCOVERY_UNKNOWN"
            );
            watch.record(
                &json!({"state":"verified","time":pfs_core::now(),"binding":report.binding,
                "verification_level":"decrypt_plaintext","objects":plan.objects.len()}),
            )?;
            report.stage = "verified";
            report.verified = true;
            Ok(())
        })();
        if let Err(e) = result {
            report.error = Some(format!("{e:#}"));
        }
        Ok(serde_json::to_value(report)?)
    }

    /// Fetch a specifically trusted point ID. The local commit appears only after
    /// authenticated readback and verification of every referenced object.
    pub fn fetch_point(
        &self,
        root: &Path,
        key: &Path,
        point: &str,
        expected: Option<&ReplicaPlan>,
    ) -> Result<Value> {
        self.fetch_checked(root, key, point, expected, None)
    }

    pub fn fetch_pinned(
        &self,
        root: &Path,
        key: &Path,
        point: &str,
        pin: &RecoveryPin,
    ) -> Result<Value> {
        self.fetch_checked(root, key, point, None, Some(pin))
    }

    fn fetch_checked(
        &self,
        root: &Path,
        key: &Path,
        point: &str,
        expected: Option<&ReplicaPlan>,
        pin: Option<&RecoveryPin>,
    ) -> Result<Value> {
        let root = pfs_core::platform::canonical(root)?;
        ensure!(root.is_dir(), "INVALID_ROOT");
        #[cfg(windows)]
        ensure!(
            pfs_core::platform::private_access(&root, true)?,
            "INSECURE_WINDOWS_ACL"
        );
        ensure!(
            !key.canonicalize()?.starts_with(&root),
            "KEY_MUST_BE_SEPARATE"
        );
        let store = self.store.as_ref();
        replicate::separate(&root, &[store])?;
        ensure!(
            !safe_child(&root, Path::new(REPLICA_INTENT))?.try_exists()?
                && !safe_child(&root, Path::new(REPLICA_COMPLETE))?.try_exists()?
                && !safe_child(&root, Path::new(pfs_core::vault::PUBLISH_OWNER))?.try_exists()?,
            "READ_ONLY_REPLICA"
        );
        let TrustedPoint {
            vault,
            plan,
            header,
            manifest,
        } = open_point(store, key, point, expected, pin)?;
        let manifest_key = format!("{POINTS}{point}.bin");
        let fixed_header = safe_child(&root, Path::new(HEADER))?;
        let mut entries = fs::read_dir(&root)?;
        if !fixed_header.try_exists()? {
            ensure!(entries.next().is_none(), "EMPTY_DESTINATION_REQUIRED");
        }
        install(&fixed_header, header.path(), |p| {
            ensure!(
                hash_path(p)? == hash_path(header.path())?,
                "TARGET_VAULT_MISMATCH"
            );
            Ok(())
        })?;
        for name in ["objects", "points", "staging"] {
            private_dir(&safe_child(&root, Path::new(name))?)?;
        }
        for obj in plan.objects.values() {
            let name = format!("objects/{}.bin", obj.generation);
            let path = safe_child(&root, Path::new(&name))?;
            if path.try_exists()? {
                vault.verify_cipher_file(obj, &path)?;
            } else {
                let copy = download(store, &name, obj.cipher_size)?;
                install(&path, copy.path(), |p| vault.verify_cipher_file(obj, p))?;
            }
        }
        install(
            &safe_child(&root, Path::new(&manifest_key))?,
            manifest.path(),
            |p| {
                ensure!(
                    hash_path(p)? == hash_path(manifest.path())?,
                    "TARGET_MANIFEST_MISMATCH"
                );
                vault.inspect_cipher_manifest(point, p)?;
                Ok(())
            },
        )?;
        Ok(
            json!({"verified":true,"point":point,"vault":vault.vault_id(),
                  "instance":store.binding().instance,"objects":plan.objects.len()}),
        )
    }
}

pub(super) fn hash_path(path: &Path) -> Result<String> {
    let stamp = pfs_core::Stamp::at(path)?;
    let mut file = stamp.open(path)?;
    let (_, digest) = full_hash(&mut file, || Ok(()))?;
    stamp.check(path, &file)?;
    Ok(digest)
}
fn freeze(root: &Path, name: &str, max: u64) -> Result<tempfile::NamedTempFile> {
    let path = safe_child(root, Path::new(name))?;
    let stamp = pfs_core::Stamp::at(&path)?;
    ensure!(stamp.size <= max, "INVALID_LENGTH");
    let mut file = stamp.open(&path)?;
    let mut tmp = scratch()?;
    ensure!(
        std::io::copy(&mut (&mut file).take(stamp.size), &mut tmp)? == stamp.size,
        "SHORT_READ"
    );
    stamp.check(&path, &file)?;
    Ok(tmp)
}
pub(super) fn download(store: &dyn Store, key: &str, max: u64) -> Result<tempfile::NamedTempFile> {
    let observed = store.stat(key)?;
    ensure!(observed.size <= max, "INVALID_LENGTH");
    let mut tmp = scratch()?;
    store.read_pinned(key, tmp.as_file_mut(), &observed, None)?;
    ensure!(
        tmp.as_file().metadata()?.len() == observed.size,
        "SHORT_READ"
    );
    Ok(tmp)
}
pub(super) fn scratch() -> Result<tempfile::NamedTempFile> {
    Ok(tempfile::NamedTempFile::new_in(
        std::env::temp_dir().canonicalize()?,
    )?)
}
pub(super) fn exists(store: &dyn Store, key: &str) -> Result<bool> {
    match store.stat(key) {
        Ok(_) => Ok(true),
        Err(e) if e.to_string() == "NOT_FOUND" => Ok(false),
        Err(e) => Err(e),
    }
}

/// Active capability validation is done once per invocation, at the first
/// large upload. Small objects retain their separate compatibility gate.
pub(super) fn create(
    store: &dyn Store,
    key: &str,
    input: &Path,
    state: &Path,
    capabilities: &mut Option<multipart::Capabilities>,
) -> Result<bool> {
    if multipart::needed(store, input.metadata()?.len()) {
        if capabilities.is_none() {
            *capabilities = Some(multipart::probe(
                store.multipart_s3().context("MULTIPART_UNSUPPORTED")?,
            )?);
        }
        return multipart::create(store, key, input, state, capabilities.as_ref().unwrap());
    }
    match store.create(key, input) {
        Ok(()) => Ok(true),
        Err(e) if e.to_string() == "PRECONDITION_FAILED" => Ok(false),
        Err(e) => Err(e),
    }
}

fn ship(
    store: &dyn Store,
    name: &str,
    input: &Path,
    verify: impl Fn(&Path) -> Result<()>,
    report: &mut Publication,
    watch: &Watch,
) -> Result<()> {
    if !exists(store, name)? {
        watch.record(&json!({"state":"may_dispatch","key":name,"time":pfs_core::now(),"binding":report.binding}))?;
        report.attempted.push(name.into());
        report.created += usize::from(create(
            store,
            name,
            input,
            &watch.0,
            &mut report
                .capabilities
                .as_mut()
                .context("PUBLISH_DISABLED")?
                .multipart,
        )?);
    }
    let copy = download(store, name, input.metadata()?.len())?;
    verify(copy.path())
}
fn install(path: &Path, input: &Path, verify: impl Fn(&Path) -> Result<()>) -> Result<()> {
    if !path.try_exists()? {
        verify(input)?;
        // The path remains safely reusable if another process proves the same immutable bytes.
        let result = publish(path, |out| {
            std::io::copy(&mut File::open(input)?, out)?;
            Ok(())
        });
        if !already_exists(&result) {
            result?;
        }
    }
    verify(path)
}
pub(super) fn already_exists(result: &Result<()>) -> bool {
    result.as_ref().is_err_and(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
    })
}
