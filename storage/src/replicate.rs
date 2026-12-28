//! Snapshot replication. Both stores retain their original roles. An incomplete
//! destination is fenced behind a durable intent until the entire snapshot is readable.
use super::{
    transfer::{HEADER, MANIFEST_MAX, POINTS, already_exists, download, exists, hash_path},
    *,
};
use pfs_core::{
    private_dir,
    vault::{
        Object, Point, REPLICA_COMPLETE as COMPLETE, REPLICA_PLAN_MAX as PLAN_LIMIT,
        REPLICA_POINT_LIMIT as POINT_LIMIT, Vault, canonical_id,
    },
};
use std::{collections::BTreeMap, fs::OpenOptions, os::unix::fs::OpenOptionsExt};

pub(super) use pfs_core::vault::REPLICA_INTENT as INTENT;
pub(super) trait StoragePlan {
    fn summary(&self) -> Result<Value>;
    fn check_stores(&self, from: &dyn Store, to: &dyn Store) -> Result<()>;
    fn check_destination(&self, to: &dyn Store) -> Result<()>;
}

impl StoragePlan for ReplicaPlan {
    fn summary(&self) -> Result<Value> {
        Ok(json!({
            "plan":digest(self.bytes()?), "source":self.from, "destination":self.to,
            "vault":self.vault, "points":self.points.len()
        }))
    }

    fn check_stores(&self, from: &dyn Store, to: &dyn Store) -> Result<()> {
        check_distinct(from, to)?;
        ensure!(
            self.from == from.binding().instance
                && self.to == to.binding().instance
                && self.source_scope == from.scope()?
                && self.target_scope == to.scope()?,
            "REPLICA_BINDING_CHANGED"
        );
        Ok(())
    }

    fn check_destination(&self, to: &dyn Store) -> Result<()> {
        self.validate()?;
        ensure!(
            self.to == to.binding().instance && self.target_scope == to.scope()?,
            "REPLICA_BINDING_CHANGED"
        );
        Ok(())
    }
}

pub(super) fn check_distinct(a: &dyn Store, b: &dyn Store) -> Result<()> {
    ensure!(
        a.binding().instance != b.binding().instance && !a.location().overlaps(&b.location()),
        "REPLICA_SCOPE_OVERLAP"
    );
    Ok(())
}

pub(super) fn separate(path: &Path, stores: &[&dyn Store]) -> Result<()> {
    ensure!(
        stores.iter().all(|s| !s.location().contains_path(path)),
        "REPLICA_LOCAL_PATH_OVERLAP"
    );
    Ok(())
}

pub(super) fn recovery_key(key: &Path) -> Result<PathBuf> {
    ensure!(fs::symlink_metadata(key)?.is_file(), "UNSAFE_KEY_FILE");
    Ok(key.canonicalize()?)
}

fn point_name(id: &str) -> String {
    format!("{POINTS}{id}.bin")
}

pub(super) fn inventory(store: &dyn Store, prefix: &str, limit: usize) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    let mut probes = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut cursor = None;
    loop {
        let page = store.list_page(prefix, cursor.as_deref(), 100)?;
        for key in page.items {
            let name = key
                .strip_prefix(prefix)
                .context("INVALID_REPLICA_INVENTORY")?;
            if let Some(probe) = name
                .strip_prefix("probe-")
                .and_then(|s| s.strip_suffix(".bin"))
                && prefix == POINTS
                && canonical_id(probe)
            {
                ensure!(
                    probes.len() < 100_000 && probes.insert(probe.to_owned()),
                    "INVALID_REPLICA_INVENTORY"
                );
                continue;
            }
            let id = name
                .strip_suffix(".bin")
                .context("INVALID_REPLICA_INVENTORY")?;
            ensure!(
                canonical_id(id) && ids.insert(id.to_owned()),
                "INVALID_REPLICA_INVENTORY"
            );
            ensure!(ids.len() <= limit, "REPLICA_INVENTORY_TOO_LARGE");
        }
        cursor = page.cursor;
        let Some(next) = &cursor else {
            break;
        };
        ensure!(
            cursors.len() < 100_000 && cursors.insert(next.clone()),
            "INVALID_CURSOR"
        );
    }
    Ok(ids)
}

pub(super) fn exact_points(store: &dyn Store, points: &BTreeMap<String, String>) -> Result<()> {
    ensure!(
        inventory(store, POINTS, POINT_LIMIT)?
            .iter()
            .eq(points.keys()),
        "REPLICA_POINT_SET_CHANGED"
    );
    Ok(())
}

pub(super) fn read_header(
    store: &dyn Store,
    key: &Path,
    expected_hash: Option<&str>,
) -> Result<(tempfile::NamedTempFile, Vault, String)> {
    let header = download(store, HEADER, 4096)?;
    let hash = hash_path(header.path())?;
    ensure!(
        expected_hash.is_none_or(|h| h == hash),
        "REPLICA_HEADER_CHANGED"
    );
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::copy(header.path(), root.join(HEADER))?;
    // Only inspect_cipher_manifest and verify_cipher_file are used on this vault.
    // They take already-frozen input paths and never access the scratch root.
    let vault = Vault::open(&root, key)?;
    Ok((header, vault, hash))
}

fn open_manifest(
    store: &dyn Store,
    vault: &Vault,
    id: &str,
    hash: Option<&str>,
) -> Result<(tempfile::NamedTempFile, Point, String)> {
    let file = download(store, &point_name(id), MANIFEST_MAX)?;
    let observed = hash_path(file.path())?;
    ensure!(
        hash.is_none_or(|h| h == observed),
        "REPLICA_MANIFEST_CHANGED"
    );
    let p = vault.inspect_cipher_manifest(id, file.path())?;
    Ok((file, p, observed))
}

#[derive(Default)]
struct Inventory {
    objects: BTreeMap<String, Object>,
    parents: BTreeMap<String, Option<String>>,
}
impl Inventory {
    fn observe(&mut self, point: Point) -> Result<()> {
        self.parents.insert(point.id, point.parent);
        for obj in point.objects.into_values() {
            if let Some(previous) = self.objects.get(&obj.generation) {
                ensure!(previous == &obj, "REPLICA_GENERATION_CONFLICT");
            } else {
                self.objects.insert(obj.generation.clone(), obj);
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        // A migration must include every referenced parent, and the parent graph
        // must be acyclic. Shared ancestry is checked once.
        let mut visited = BTreeSet::new();
        for start in self.parents.keys() {
            let mut path = BTreeSet::new();
            let mut cursor = Some(start);
            while let Some(id) = cursor {
                if visited.contains(id) {
                    break;
                }
                ensure!(path.insert(id), "REPLICA_PARENT_CYCLE");
                cursor = self
                    .parents
                    .get(id)
                    .context("REPLICA_PARENT_MISSING")?
                    .as_ref();
            }
            visited.extend(path);
        }
        Ok(())
    }

    fn load(store: &dyn Store, vault: &Vault, plan: &ReplicaPlan) -> Result<Self> {
        let mut inventory = Self::default();
        for (id, h) in &plan.points {
            let (_, p, _) = open_manifest(store, vault, id, Some(h))?;
            inventory.observe(p)?;
        }
        inventory.validate()?;
        Ok(inventory)
    }
}

pub(super) fn trusted_point_ids(ids: &[String]) -> Result<BTreeSet<String>> {
    ensure!(
        !ids.is_empty() && ids.len() <= POINT_LIMIT,
        "INVALID_REPLICA_POINT_SET"
    );
    let expected: BTreeSet<_> = ids.iter().cloned().collect();
    ensure!(
        expected.len() == ids.len() && expected.iter().all(|p| canonical_id(p)),
        "INVALID_REPLICA_POINT_SET"
    );
    Ok(expected)
}

/// Pin an explicit complete inventory and verify the authenticated parent graph.
pub(super) fn inspect_points(
    store: &dyn Store,
    key: &Path,
    expected: &BTreeSet<String>,
) -> Result<(String, String, BTreeMap<String, String>)> {
    ensure!(
        inventory(store, POINTS, POINT_LIMIT)? == *expected,
        "REPLICA_POINT_SET_CHANGED"
    );
    let (_, vault, header) = read_header(store, key, None)?;
    let mut inventory = Inventory::default();
    let mut points = BTreeMap::new();
    for p in expected {
        let (_, manifest, hash) = open_manifest(store, &vault, p, None)?;
        inventory.observe(manifest)?;
        points.insert(p.clone(), hash);
    }
    inventory.validate()?;
    exact_points(store, &points)?;
    Ok((vault.vault_id().into(), header, points))
}

/// Recheck the whole metadata lineage against an independently pinned plan.
pub(super) fn check_snapshot(store: &dyn Store, key: &Path, plan: &ReplicaPlan) -> Result<()> {
    exact_points(store, &plan.points)?;
    let (_, vault, _) = read_header(store, key, Some(&plan.header))?;
    ensure!(vault.vault_id() == plan.vault, "REPLICA_HEADER_CHANGED");
    Inventory::load(store, &vault, plan)?;
    exact_points(store, &plan.points)
}

fn object_name(id: &str) -> String {
    format!("objects/{id}.bin")
}

fn read_flag(store: &dyn Store, name: &str) -> Result<Option<ReplicaPlan>> {
    if exists(store, name)? {
        Ok(Some(ReplicaPlan::read(
            download(store, name, PLAN_LIMIT)?.path(),
        )?))
    } else {
        Ok(None)
    }
}

pub(super) fn require_readable(store: &dyn Store) -> Result<Option<ReplicaPlan>> {
    let intent = read_flag(store, INTENT)?;
    let completed = read_flag(store, COMPLETE)?;
    ensure!(intent == completed, "INCOMPLETE_REPLICA");
    if let Some(plan) = &completed {
        plan.check_destination(store)?;
    }
    Ok(completed)
}

pub(super) fn check_read_pin(
    plan: Option<&ReplicaPlan>,
    point: &str,
    header: &Path,
    manifest: &Path,
) -> Result<()> {
    if let Some(plan) = plan {
        let hash = plan.point_digest(point)?;
        ensure!(hash_path(header)? == plan.header, "REPLICA_HEADER_CHANGED");
        ensure!(hash_path(manifest)? == hash, "REPLICA_MANIFEST_CHANGED");
    }
    Ok(())
}

struct Journal {
    base: PathBuf,
    plan: String,
    _lock: File,
}
impl Journal {
    fn open(state: &Path, plan: &ReplicaPlan) -> Result<Self> {
        let base = private_dir(state)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(base.join("replica.lock"))?;
        ensure!(lock.metadata()?.is_file(), "INVALID_REPLICA_LOCK");
        lock.try_lock().context("REPLICA_BUSY")?;
        let pinned = safe_child(&base, Path::new("replica-plan.json"))?;
        if !pinned.try_exists()? {
            let result = plan.save(&pinned);
            if !already_exists(&result) {
                result?;
            }
        }
        ensure!(&ReplicaPlan::read(&pinned)? == plan, "REPLICA_PLAN_CHANGED");
        Ok(Self {
            base,
            plan: digest(plan.bytes()?),
            _lock: lock,
        })
    }

    fn record(&self, mut value: Value) -> Result<()> {
        value["plan"] = json!(self.plan);
        value["time"] = json!(pfs_core::now());
        publish(&self.base.join(format!("{}.json", id())), |f| {
            Ok(serde_json::to_writer(f, &value)?)
        })
    }
}

fn send(
    store: &dyn Store,
    key: &str,
    file: &Path,
    journal: &Journal,
    capabilities: &mut Option<multipart::Capabilities>,
) -> Result<bool> {
    if exists(store, key)? {
        return Ok(false);
    }
    journal.record(json!({"key":key,"state":"may_dispatch"}))?;
    transfer::create(store, key, file, &journal.base, capabilities)
}

impl Session {
    /// Build a trusted point inventory. The caller supplies the full known point
    /// list; the live store's listing must agree. The output is a local, private file.
    pub fn plan_replica(
        &self,
        destination: &Session,
        key: &Path,
        point_ids: &[String],
        path: &Path,
    ) -> Result<Value> {
        let from = self.store.as_ref();
        let to = destination.store.as_ref();
        check_distinct(from, to)?;
        let key = recovery_key(key)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = parent
            .canonicalize()?
            .join(path.file_name().context("INVALID_PATH")?);
        separate(&key, &[from, to])?;
        separate(&path, &[from, to])?;
        let source_plan = require_readable(from)?;
        let (vault, header, points) = inspect_points(from, &key, &trusted_point_ids(point_ids)?)?;
        let plan = ReplicaPlan {
            schema: 1,
            plugin_api: API,
            from: from.binding().instance.clone(),
            to: to.binding().instance.clone(),
            source_scope: from.scope()?,
            target_scope: to.scope()?,
            vault,
            header,
            points,
        };
        if let Some(source_plan) = source_plan {
            ensure!(
                source_plan.points == plan.points
                    && source_plan.header == plan.header
                    && source_plan.vault == plan.vault,
                "SOURCE_REPLICA_PLAN_CHANGED"
            );
        }
        plan.save(&path)?;
        plan.summary()
    }

    /// Copy sorted immutable generations, then exact encrypted manifests. All
    /// writes are conditional. A target reserved for one plan cannot be repurposed.
    pub fn copy_replica(
        &self,
        destination: &Session,
        key: &Path,
        plan: &ReplicaPlan,
        state: &Path,
    ) -> Result<Value> {
        // Check both authorized scopes before even reading role markers.
        plan.check_stores(self.store.as_ref(), destination.store.as_ref())?;
        role::require_unmanaged(destination.store.as_ref())?;
        self.copy_replica_inner(destination, key, plan, state, false)
    }

    pub(super) fn copy_replica_inner(
        &self,
        destination: &Session,
        key: &Path,
        plan: &ReplicaPlan,
        state: &Path,
        role_authorized: bool,
    ) -> Result<Value> {
        let from = self.store.as_ref();
        let to = destination.store.as_ref();
        plan.check_stores(from, to)?;
        let key = recovery_key(key)?;
        let state = if state.exists() {
            state.canonicalize()?
        } else {
            state
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .canonicalize()?
                .join(state.file_name().context("INVALID_PATH")?)
        };
        separate(&state, &[from, to])?;
        ensure!(!key.starts_with(&state), "KEY_MUST_BE_SEPARATE");
        separate(&key, &[from, to])?;
        let journal = Journal::open(&state, plan)?;
        let mut report = plan.summary()?;
        report["verified"] = json!(false);
        report["stage"] = json!("source");
        let result = (|| -> Result<()> {
            let source_plan = require_readable(from)?;
            if let Some(source_plan) = source_plan {
                let pinned_points_match = if role_authorized {
                    source_plan
                        .points
                        .iter()
                        .all(|(p, h)| plan.points.get(p) == Some(h))
                } else {
                    source_plan.points == plan.points
                };
                ensure!(
                    pinned_points_match
                        && source_plan.header == plan.header
                        && source_plan.vault == plan.vault,
                    "SOURCE_REPLICA_PLAN_CHANGED"
                );
            }
            exact_points(from, &plan.points)?;
            let (header, vault, _) = read_header(from, &key, Some(&plan.header))?;
            ensure!(vault.vault_id() == plan.vault, "REPLICA_HEADER_CHANGED");
            let inventory = Inventory::load(from, &vault, plan)?;
            report["stage"] = json!("target");
            let intent = read_flag(to, INTENT)?;
            let complete = read_flag(to, COMPLETE)?;
            match (&intent, &complete) {
                (None, None) => {
                    ensure!(!exists(to, HEADER)?, "REPLICA_TARGET_NOT_EMPTY");
                    self::inventory(to, POINTS, 0).context("REPLICA_TARGET_NOT_EMPTY")?;
                    self::inventory(to, "objects/", 0).context("REPLICA_TARGET_NOT_EMPTY")?;
                }
                (Some(i), c) => {
                    ensure!(
                        i == plan && c.as_ref().is_none_or(|c| c == plan),
                        "REPLICA_PLAN_CHANGED"
                    );
                    if c.is_some() {
                        let v = destination.verify_replica(&key, plan)?;
                        report["verified"] = json!(true);
                        report["stage"] = json!("verified");
                        report["objects"] = v["objects"].clone();
                        report["created"] = json!(0);
                        return Ok(());
                    }
                }
                _ => bail!("INCOMPLETE_REPLICA"),
            }
            if exists(to, HEADER)? {
                read_header(to, &key, Some(&plan.header))?;
            }
            let target_points = self::inventory(to, POINTS, POINT_LIMIT)?;
            let target_objects = self::inventory(to, "objects/", inventory.objects.len())?;
            ensure!(
                target_points.iter().all(|p| plan.points.contains_key(p))
                    && target_objects
                        .iter()
                        .all(|g| inventory.objects.contains_key(g)),
                "UNEXPECTED_REPLICA_OBJECT"
            );
            report["stage"] = json!("probe");
            let capabilities = probe(to, Some(POINTS))?;
            let allowed = capabilities.can_publish;
            report["capabilities"] = serde_json::to_value(capabilities)?;
            ensure!(allowed, "PUBLISH_DISABLED");
            let flags = tempfile::NamedTempFile::new()?;
            fs::write(flags.path(), plan.bytes()?)?;
            report["stage"] = json!("intent");
            let mut multipart = None;
            send(to, INTENT, flags.path(), &journal, &mut multipart)?;
            ensure!(
                read_flag(to, INTENT)?.as_ref() == Some(plan),
                "REPLICA_PLAN_CHANGED"
            );
            send(to, HEADER, header.path(), &journal, &mut multipart)?;
            read_header(to, &key, Some(&plan.header))?;
            report["stage"] = json!("objects");
            let mut created = 0;
            for obj in inventory.objects.values() {
                let name = object_name(&obj.generation);
                if !exists(to, &name)? {
                    let cipher = download(from, &name, obj.cipher_size)?;
                    vault.verify_cipher_file(obj, cipher.path())?;
                    let result = send(to, &name, cipher.path(), &journal, &mut multipart);
                    report["capabilities"]["multipart"] = serde_json::to_value(&multipart)?;
                    created += usize::from(result?);
                }
                let cipher = download(to, &name, obj.cipher_size)?;
                vault.verify_cipher_file(obj, cipher.path())?;
            }
            report["stage"] = json!("manifests");
            for (p, hash) in &plan.points {
                let name = point_name(p);
                if !exists(to, &name)? {
                    let (input, _, _) = open_manifest(from, &vault, p, Some(hash))?;
                    let result = send(to, &name, input.path(), &journal, &mut multipart);
                    report["capabilities"]["multipart"] = serde_json::to_value(&multipart)?;
                    result?;
                }
                open_manifest(to, &vault, p, Some(hash))?;
            }
            report["stage"] = json!("seal");
            exact_points(to, &plan.points)?;
            exact_points(from, &plan.points)?;
            read_header(from, &key, Some(&plan.header))?;
            ensure!(
                self::inventory(to, "objects/", inventory.objects.len())?
                    .iter()
                    .eq(inventory.objects.keys()),
                "REPLICA_OBJECT_SET_CHANGED"
            );
            send(to, COMPLETE, flags.path(), &journal, &mut multipart)?;
            ensure!(
                require_readable(to)?.as_ref() == Some(plan),
                "REPLICA_PLAN_CHANGED"
            );
            report["objects"] = json!(inventory.objects.len());
            report["created"] = json!(created);
            journal.record(json!({"state":"verified","objects":inventory.objects.len()}))?;
            report["verified"] = json!(true);
            report["stage"] = json!("verified");
            Ok(())
        })();
        if let Err(e) = result {
            report["error"] = json!(format!("{e:#}"));
        }
        Ok(report)
    }

    /// Check the destination and every referenced generation using only the
    /// original trusted plan and the key. No access to the source is required.
    pub fn verify_replica(&self, key: &Path, plan: &ReplicaPlan) -> Result<Value> {
        let store = self.store.as_ref();
        plan.check_destination(store)?;
        let key = recovery_key(key)?;
        separate(&key, &[store])?;
        ensure!(
            read_flag(store, INTENT)?.as_ref() == Some(plan)
                && read_flag(store, COMPLETE)?.as_ref() == Some(plan),
            "INCOMPLETE_REPLICA"
        );
        exact_points(store, &plan.points)?;
        let (_, vault, _) = read_header(store, &key, Some(&plan.header))?;
        ensure!(vault.vault_id() == plan.vault, "REPLICA_HEADER_CHANGED");
        let inventory = Inventory::load(store, &vault, plan)?;
        ensure!(
            self::inventory(store, "objects/", inventory.objects.len())?
                .iter()
                .eq(inventory.objects.keys()),
            "REPLICA_OBJECT_SET_CHANGED"
        );
        for obj in inventory.objects.values() {
            let cipher = download(store, &object_name(&obj.generation), obj.cipher_size)?;
            vault.verify_cipher_file(obj, cipher.path())?;
        }
        exact_points(store, &plan.points)?;
        let mut report = plan.summary()?;
        report["verified"] = json!(true);
        report["objects"] = json!(inventory.objects.len());
        Ok(report)
    }
}
