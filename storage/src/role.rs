//! Authority for one installation and one recovery-point vault. State is local,
//! fsynced and tied to its directory identity. A store's immutable owner marker
//! fences the ordinary publishing paths, but never grants publication on its own.
use super::{
    replicate::{self, StoragePlan},
    transfer::{self, POINTS, exists, hash_path},
    *,
};
use pfs_core::{
    Stamp, private_dir,
    vault::{PUBLISH_OWNER, REPLICA_POINT_LIMIT, Vault, canonical_id},
};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
};

const RETIRED: &str = "pfs.retired-owner.json";
const SCHEMA: u32 = 1;
const MAX_STATE: u64 = 16 * 1024 * 1024;
const MAX_ENDPOINTS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    instance: String,
    scope: String,
    seal: Option<String>,
}

impl Endpoint {
    fn at(store: &dyn Store, seal: Option<String>) -> Result<Self> {
        Ok(Self {
            instance: store.binding().instance.clone(),
            scope: store.scope()?,
            seal,
        })
    }

    fn check(&self, store: &dyn Store) -> Result<()> {
        ensure!(
            self.instance == store.binding().instance && self.scope == store.scope()?,
            "ROLE_BINDING_CHANGED"
        );
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            valid_instance(&self.instance)
                && is_digest(&self.scope)
                && self.seal.as_deref().is_none_or(is_digest),
            "INVALID_ROLE_STATE"
        );
        Ok(())
    }

    fn check_seal(&self, store: &dyn Store) -> Result<Option<ReplicaPlan>> {
        let seal = replicate::require_readable(store)?;
        ensure!(plan_hash(seal.as_ref())? == self.seal, "ROLE_SEAL_CHANGED");
        Ok(seal)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    schema: u32,
    role: String,
    scope: String,
    vault: String,
    header: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    source: Owner,
    destination_scope: String,
    plan: String,
}

impl Retirement {
    fn for_plan(state: &State, plan: &ReplicaPlan) -> Result<Self> {
        Ok(Self {
            source: state.owner(state.active()),
            destination_scope: plan.target_scope.clone(),
            plan: digest(plan.bytes()?),
        })
    }

    fn read(store: &dyn Store) -> Result<Option<Self>> {
        if !exists(store, RETIRED)? {
            return Ok(None);
        }
        let file = transfer::download(store, RETIRED, 4096)?;
        Ok(Some(read_json(file.path(), 4096)?))
    }

    fn seal(&self, store: &dyn Store) -> Result<()> {
        install_marker(store, RETIRED, self)?;
        ensure!(
            Self::read(store)?.as_ref() == Some(self),
            "ROLE_RETIREMENT_CHANGED"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PointPin {
    hash: String,
    introduced: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
    Enrolling,
    Active,
    Publishing { point: String, hash: String },
    Copying { destination: Endpoint },
    Sealing { destination: Endpoint },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema: u32,
    plugin_api: u32,
    id: String,
    directory: String,
    vault: String,
    header: String,
    endpoints: Vec<Endpoint>,
    points: BTreeMap<String, PointPin>,
    phase: Phase,
}

impl State {
    fn active(&self) -> &Endpoint {
        self.endpoints.last().expect("validated state")
    }

    fn owner(&self, endpoint: &Endpoint) -> Owner {
        Owner {
            schema: SCHEMA,
            role: self.id.clone(),
            scope: endpoint.scope.clone(),
            vault: self.vault.clone(),
            header: self.header.clone(),
        }
    }

    fn validate(&self, directory: &str) -> Result<()> {
        ensure!(
            self.schema == SCHEMA && self.plugin_api == API,
            "UNSUPPORTED_ROLE_STATE"
        );
        ensure!(self.directory == directory, "ROLE_DIRECTORY_CHANGED");
        ensure!(
            canonical_id(&self.id)
                && canonical_id(&self.vault)
                && is_digest(&self.header)
                && (1..=MAX_ENDPOINTS).contains(&self.endpoints.len())
                && (1..=REPLICA_POINT_LIMIT).contains(&self.points.len())
                && self.points.iter().all(|(id, pin)| canonical_id(id)
                    && is_digest(&pin.hash)
                    && pin.introduced < self.endpoints.len()),
            "INVALID_ROLE_STATE"
        );
        let mut instances = BTreeSet::new();
        let mut scopes = BTreeSet::new();
        for (i, endpoint) in self.endpoints.iter().enumerate() {
            endpoint.validate()?;
            ensure!(
                endpoint.seal.is_some() == (i > 0)
                    && instances.insert(&endpoint.instance)
                    && scopes.insert(&endpoint.scope),
                "INVALID_ROLE_STATE"
            );
        }
        match &self.phase {
            Phase::Enrolling => ensure!(self.endpoints.len() == 1, "INVALID_ROLE_STATE"),
            Phase::Active => {}
            Phase::Publishing { point, hash } => ensure!(
                canonical_id(point)
                    && is_digest(hash)
                    && !self.points.contains_key(point)
                    && self.points.len() < REPLICA_POINT_LIMIT,
                "INVALID_ROLE_STATE"
            ),
            Phase::Copying { destination } | Phase::Sealing { destination } => {
                destination.validate()?;
                ensure!(
                    self.endpoints.len() < MAX_ENDPOINTS
                        && !instances.contains(&destination.instance)
                        && !scopes.contains(&destination.scope)
                        && destination.seal.as_ref()
                            == plan_hash(Some(&self.replica_plan(destination)))?.as_ref(),
                    "INVALID_ROLE_STATE"
                );
            }
        }
        Ok(())
    }

    fn replica_plan(&self, to: &Endpoint) -> ReplicaPlan {
        ReplicaPlan {
            schema: 1,
            plugin_api: API,
            from: self.active().instance.clone(),
            to: to.instance.clone(),
            source_scope: self.active().scope.clone(),
            target_scope: to.scope.clone(),
            vault: self.vault.clone(),
            header: self.header.clone(),
            points: self
                .points
                .iter()
                .map(|(id, pin)| (id.clone(), pin.hash.clone()))
                .collect(),
        }
    }

    fn check_owner(&self, store: &dyn Store) -> Result<()> {
        self.active().check(store)?;
        require_owner(store, &self.owner(self.active()))?;
        self.active().check_seal(store)?;
        Ok(())
    }

    fn check_current(&self, store: &dyn Store) -> Result<()> {
        self.check_owner(store)?;
        ensure!(!exists(store, RETIRED)?, "ROLE_SOURCE_RETIRED");
        Ok(())
    }

    fn inventory_matches(&self, store: &dyn Store, extra: Option<&str>) -> Result<()> {
        let actual = replicate::inventory(store, POINTS, REPLICA_POINT_LIMIT)?;
        ensure!(
            self.points.keys().all(|p| actual.contains(p))
                && actual
                    .iter()
                    .all(|p| self.points.contains_key(p) || Some(p.as_str()) == extra),
            "ROLE_POINT_SET_CHANGED"
        );
        Ok(())
    }

    fn status(&self) -> Result<Value> {
        Ok(json!({
            "role": self.id, "phase":self.phase,
            "active":self.active().instance,
            "retired":self.endpoints[..self.endpoints.len()-1].iter()
                .map(|e| &e.instance).collect::<Vec<_>>(),
            "vault":self.vault, "points":self.points.len(),
            "point_ids":self.points.keys().collect::<Vec<_>>(),
        }))
    }
}

struct Role {
    base: PathBuf,
    directory: String,
    lock: File,
}

impl Role {
    fn open(dir: &Path, create: bool) -> Result<Self> {
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let path = safe_child(
            &parent,
            Path::new(dir.file_name().context("INVALID_ROLE_HOME")?),
        )?;
        let base = if create { private_dir(&path)? } else { path };
        let m = fs::metadata(&base)?;
        ensure!(
            m.is_dir()
                && m.permissions().mode() & 0o077 == 0
                && m.uid() == unsafe { libc::geteuid() },
            "INSECURE_ROLE_HOME"
        );
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(base.join(".lock"))?;
        let lock_m = lock.metadata()?;
        ensure!(
            lock_m.is_file() && lock_m.uid() == m.uid() && lock_m.mode() & 0o077 == 0,
            "INVALID_ROLE_LOCK"
        );
        lock.try_lock().context("ROLE_BUSY")?;
        if create {
            File::open(&parent)?.sync_all()?;
        }
        Ok(Self {
            base,
            directory: pfs_core::identity(&m),
            lock,
        })
    }

    fn state_path(&self) -> Result<PathBuf> {
        safe_child(&self.base, Path::new("role.json"))
    }

    fn check_home(&self) -> Result<()> {
        ensure!(
            self.base.canonicalize()? == self.base
                && pfs_core::identity(&fs::metadata(&self.base)?) == self.directory
                && pfs_core::identity(&fs::symlink_metadata(self.base.join(".lock"))?)
                    == pfs_core::identity(&self.lock.metadata()?),
            "ROLE_DIRECTORY_CHANGED"
        );
        Ok(())
    }

    fn separate(&self, stores: &[&dyn Store], paths: &[&Path]) -> Result<()> {
        self.check_home()?;
        replicate::separate(&self.base, stores)?;
        for path in paths {
            ensure!(
                !path.starts_with(&self.base) && !self.base.starts_with(path),
                "ROLE_PATH_OVERLAP"
            );
            replicate::separate(path, stores)?;
        }
        Ok(())
    }

    fn read(&self) -> Result<State> {
        self.check_home()?;
        let path = self.state_path()?;
        let m = fs::symlink_metadata(&path)?;
        ensure!(
            m.is_file()
                && m.permissions().mode() & 0o077 == 0
                && m.uid() == unsafe { libc::geteuid() },
            "INSECURE_ROLE_STATE"
        );
        let value: State = read_json(&path, MAX_STATE)?;
        value.validate(&self.directory)?;
        Ok(value)
    }

    fn save(&self, s: &State) -> Result<()> {
        self.check_home()?;
        s.validate(&self.directory)?;
        let data = serde_json::to_vec(s)?;
        ensure!(data.len() as u64 <= MAX_STATE, "ROLE_STATE_TOO_LARGE");
        let mut tmp = tempfile::NamedTempFile::new_in(&self.base)?;
        tmp.write_all(&data)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.state_path()?).map_err(|e| e.error)?;
        File::open(&self.base)?
            .sync_all()
            .context("ROLE_STATE_WRITE_UNKNOWN")
    }
}

impl Drop for Role {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> Result<T> {
    let stamp = Stamp::at(path)?;
    ensure!((2..=limit).contains(&stamp.size), "INVALID_LENGTH");
    let mut file = stamp.open(path)?;
    let mut data = Vec::new();
    (&mut file).take(stamp.size + 1).read_to_end(&mut data)?;
    stamp.check(path, &file)?;
    ensure!(data.len() as u64 == stamp.size, "SHORT_READ");
    Ok(serde_json::from_slice(&data)?)
}

fn valid_instance(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128
}

fn is_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn plan_hash(plan: Option<&ReplicaPlan>) -> Result<Option<String>> {
    plan.map(|p| p.bytes().map(digest)).transpose()
}

fn read_owner(store: &dyn Store) -> Result<Option<Owner>> {
    if !exists(store, PUBLISH_OWNER)? {
        return Ok(None);
    }
    let file = transfer::download(store, PUBLISH_OWNER, 4096)?;
    let owner: Owner = read_json(file.path(), 4096)?;
    ensure!(
        owner.schema == SCHEMA
            && canonical_id(&owner.role)
            && canonical_id(&owner.vault)
            && is_digest(&owner.header)
            && owner.scope == store.scope()?,
        "INVALID_ROLE_OWNER"
    );
    Ok(Some(owner))
}

fn require_owner(store: &dyn Store, expected: &Owner) -> Result<()> {
    ensure!(
        read_owner(store)?.as_ref() == Some(expected),
        "ROLE_OWNER_CHANGED"
    );
    Ok(())
}

pub(super) fn require_unmanaged(store: &dyn Store) -> Result<()> {
    ensure!(
        !exists(store, PUBLISH_OWNER)? && !exists(store, RETIRED)?,
        "ROLE_REQUIRED"
    );
    Ok(())
}

fn install_marker(store: &dyn Store, key: &str, marker: &impl Serialize) -> Result<()> {
    if !exists(store, key)? {
        let mut file = transfer::scratch()?;
        serde_json::to_writer(&mut file, marker)?;
        match store.create(key, file.path()) {
            Ok(()) => {}
            Err(e) if e.to_string() == "PRECONDITION_FAILED" => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn install_owner(store: &dyn Store, owner: &Owner) -> Result<()> {
    // Callers must prove conditional creation before placing a new marker.
    install_marker(store, PUBLISH_OWNER, owner)?;
    require_owner(store, owner)
}

fn output_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    safe_child(
        &parent,
        Path::new(path.file_name().context("INVALID_PATH")?),
    )
}

fn check_empty_dir(path: &Path) -> Result<PathBuf> {
    ensure!(fs::symlink_metadata(path)?.is_dir(), "INVALID_ROOT");
    let path = path.canonicalize()?;
    let md = fs::metadata(&path)?;
    ensure!(
        md.permissions().mode() & 0o077 == 0 && md.uid() == unsafe { libc::geteuid() },
        "INSECURE_TRIAL_HOME"
    );
    ensure!(
        fs::read_dir(&path)?.next().is_none(),
        "EMPTY_DESTINATION_REQUIRED"
    );
    Ok(path)
}

/// A portable read pin, independent of the authority state directory. Trusted
/// as local caller input. It contains no recovery key and cannot authorize writes.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryPin {
    schema: u32,
    endpoint: Endpoint,
    owner: Owner,
    point: String,
    manifest: String,
}

impl RecoveryPin {
    pub fn read(path: &Path) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "INVALID_RECOVERY_PIN"
        );
        let pin: Self = read_json(&path.canonicalize()?, 4096)?;
        pin.endpoint.validate()?;
        ensure!(
            pin.schema == SCHEMA
                && pin.owner.schema == SCHEMA
                && canonical_id(&pin.owner.role)
                && canonical_id(&pin.owner.vault)
                && pin.owner.scope == pin.endpoint.scope
                && is_digest(&pin.owner.header)
                && canonical_id(&pin.point)
                && is_digest(&pin.manifest),
            "INVALID_RECOVERY_PIN"
        );
        Ok(pin)
    }

    pub(super) fn check_store(&self, store: &dyn Store, point: &str) -> Result<()> {
        ensure!(self.point == point, "RECOVERY_PIN_CHANGED");
        self.endpoint.check(store)?;
        require_owner(store, &self.owner)?;
        self.endpoint.check_seal(store)?;
        Ok(())
    }

    pub(super) fn check_bytes(&self, header: &Path, manifest: &Path) -> Result<()> {
        ensure!(
            hash_path(header)? == self.owner.header && hash_path(manifest)? == self.manifest,
            "RECOVERY_PIN_CHANGED"
        );
        Ok(())
    }
}

pub fn role_status(home: &Path) -> Result<Value> {
    Role::open(home, false)?.read()?.status()
}

impl Session {
    /// Enrol a previously published unowned vault. Do this with legacy writers
    /// already stopped. Enrolling is durable before any remote ownership attempt.
    pub fn adopt_role(&self, home: &Path, key: &Path, ids: &[String]) -> Result<Value> {
        let store = self.store.as_ref();
        let key = replicate::recovery_key(key)?;
        let home_path = output_path(home)?;
        replicate::separate(&home_path, &[store])?;
        let home = Role::open(&home_path, true)?;
        home.separate(&[store], &[&key])?;
        let endpoint = Endpoint::at(store, None)?;
        endpoint.check_seal(store)?;
        let trusted = replicate::trusted_point_ids(ids)?;
        let mut state = if home.state_path()?.try_exists()? {
            let state = home.read()?;
            state.active().check(store)?;
            ensure!(
                state.endpoints.len() == 1
                    && matches!(state.phase, Phase::Enrolling | Phase::Active)
                    && state.points.keys().eq(trusted.iter()),
                "ROLE_ALREADY_INITIALIZED"
            );
            let (vault, header, observed) = replicate::inspect_points(store, &key, &trusted)?;
            ensure!(
                vault == state.vault && header == state.header,
                "REPLICA_HEADER_CHANGED"
            );
            ensure!(
                state
                    .points
                    .iter()
                    .all(|(point, pin)| observed.get(point) == Some(&pin.hash)),
                "ROLE_MANIFEST_CHANGED"
            );
            state
        } else {
            ensure!(
                fs::read_dir(&home.base)?.all(|e| e.is_ok_and(|e| e.file_name() == ".lock"
                    || e.file_name().to_string_lossy().starts_with(".tmp"))),
                "EMPTY_ROLE_HOME_REQUIRED"
            );
            require_unmanaged(store)?;
            let (vault, header, points) = replicate::inspect_points(store, &key, &trusted)?;
            let state = State {
                schema: SCHEMA,
                plugin_api: API,
                id: id(),
                directory: home.directory.clone(),
                vault,
                header,
                endpoints: vec![endpoint],
                points: points
                    .into_iter()
                    .map(|(p, hash)| {
                        (
                            p,
                            PointPin {
                                hash,
                                introduced: 0,
                            },
                        )
                    })
                    .collect(),
                phase: Phase::Enrolling,
            };
            home.save(&state)?;
            state
        };
        ensure!(!exists(store, RETIRED)?, "ROLE_SOURCE_RETIRED");
        let expected = state.owner(state.active());
        if matches!(state.phase, Phase::Enrolling) {
            if exists(store, PUBLISH_OWNER)? {
                require_owner(store, &expected)?;
            } else {
                let probe = probe(store, Some(POINTS))?;
                ensure!(probe.can_publish, "PUBLISH_DISABLED");
                install_owner(store, &expected)?;
            }
            state.phase = Phase::Active;
            home.save(&state)?;
        } else {
            require_owner(store, &expected)?;
        }
        state.status()
    }

    pub fn role_pin(&self, dir: &Path, point: &str, output: &Path) -> Result<Value> {
        let store = self.store.as_ref();
        let role = Role::open(dir, false)?;
        let output = output_path(output)?;
        role.separate(&[store], &[&output])?;
        let state = role.read()?;
        ensure!(!matches!(state.phase, Phase::Enrolling), "ROLE_NOT_ACTIVE");
        let index = state
            .endpoints
            .iter()
            .position(|e| e.instance == store.binding().instance)
            .context("ROLE_BINDING_CHANGED")?;
        let endpoint = &state.endpoints[index];
        endpoint.check(store)?;
        let point_pin = state.points.get(point).context("ROLE_POINT_UNKNOWN")?;
        ensure!(point_pin.introduced <= index, "ROLE_POINT_UNKNOWN");
        let pin = RecoveryPin {
            schema: SCHEMA,
            endpoint: endpoint.clone(),
            owner: state.owner(endpoint),
            point: point.into(),
            manifest: point_pin.hash.clone(),
        };
        // Pin export is derived entirely from trusted local history. The chosen
        // endpoint can be offline. Its markers are checked when the pin is used.
        publish(&output, |f| Ok(serde_json::to_writer(f, &pin)?))?;
        Ok(json!({"instance":endpoint.instance,"point":point,"pin_exported":true}))
    }

    pub fn publish_role_point(
        &self,
        dir: &Path,
        root: &Path,
        key: &Path,
        point: &str,
    ) -> Result<Value> {
        let store = self.store.as_ref();
        let role = Role::open(dir, false)?;
        let key = replicate::recovery_key(key)?;
        let root = root.canonicalize()?;
        role.separate(&[store], &[&key, &root])?;
        ensure!(!key.starts_with(&root), "KEY_MUST_BE_SEPARATE");
        let mut state = role.read()?;
        state.check_current(store)?;
        ensure!(
            matches!(state.phase, Phase::Active | Phase::Publishing { .. }),
            "ROLE_PAUSED"
        );
        let prepared = transfer::PreparedPoint::open(&root, &key, point)?;
        ensure!(
            prepared.header_hash == state.header && prepared.vault.vault_id() == state.vault,
            "ROLE_HEADER_CHANGED"
        );
        let already = state.points.get(point);
        let mut append = false;
        match &state.phase {
            Phase::Active => {
                state.inventory_matches(store, None)?;
                if let Some(pin) = already {
                    ensure!(prepared.manifest_hash == pin.hash, "ROLE_MANIFEST_CHANGED");
                } else {
                    ensure!(state.points.len() < REPLICA_POINT_LIMIT, "ROLE_POINT_LIMIT");
                    ensure!(
                        !exists(store, &prepared.manifest_key)?,
                        "ROLE_UNTRACKED_POINT"
                    );
                    ensure!(
                        prepared
                            .plan
                            .parent
                            .as_ref()
                            .is_some_and(|p| state.points.contains_key(p)),
                        "ROLE_PARENT_UNKNOWN"
                    );
                    append = true;
                    state.phase = Phase::Publishing {
                        point: point.into(),
                        hash: prepared.manifest_hash.clone(),
                    };
                    role.save(&state)?;
                }
            }
            Phase::Publishing {
                point: pending,
                hash,
            } => {
                ensure!(
                    pending == point && *hash == prepared.manifest_hash,
                    "ROLE_PUBLICATION_PENDING"
                );
                state.inventory_matches(store, Some(point))?;
                append = true;
            }
            _ => bail!("ROLE_PAUSED"),
        }
        let hash = prepared.manifest_hash.clone();
        let mut report = self.publish_prepared(prepared, false)?;
        if report["verified"] == true && append {
            state.points.insert(
                point.into(),
                PointPin {
                    hash,
                    introduced: state.endpoints.len() - 1,
                },
            );
            state.inventory_matches(store, None)?;
            state.check_current(store)?;
            state.phase = Phase::Active;
            role.save(&state)?;
        }
        report["role"] = json!(state.id);
        report["role_phase"] = json!(state.phase);
        Ok(report)
    }

    pub fn copy_role(&self, destination: &Session, dir: &Path, key: &Path) -> Result<Value> {
        let from = self.store.as_ref();
        let to = destination.store.as_ref();
        replicate::check_distinct(from, to)?;
        let key = replicate::recovery_key(key)?;
        let role = Role::open(dir, false)?;
        role.separate(&[from, to], &[&key])?;
        let mut state = role.read()?;
        state.check_owner(from)?;
        state.inventory_matches(from, None)?;
        let mut seal_started = false;
        let plan = match &state.phase {
            Phase::Active => {
                ensure!(!exists(from, RETIRED)?, "ROLE_SOURCE_RETIRED");
                ensure!(
                    state.endpoints.len() < MAX_ENDPOINTS,
                    "ROLE_MIGRATION_LIMIT"
                );
                let mut endpoint = Endpoint::at(to, None)?;
                let plan = state.replica_plan(&endpoint);
                endpoint.seal = plan_hash(Some(&plan))?;
                // Do not select an already-owned or sealed endpoint for a new migration.
                require_unmanaged(to)?;
                ensure!(
                    replicate::require_readable(to)?.is_none() && !exists(to, transfer::HEADER)?,
                    "ROLE_TARGET_RESERVED"
                );
                state.phase = Phase::Copying {
                    destination: endpoint,
                };
                role.save(&state)?;
                plan
            }
            Phase::Copying { destination } | Phase::Sealing { destination } => {
                seal_started = matches!(state.phase, Phase::Sealing { .. });
                destination.check(to)?;
                if exists(to, PUBLISH_OWNER)? {
                    require_owner(to, &state.owner(destination))?;
                }
                state.replica_plan(destination)
            }
            _ => bail!("ROLE_PAUSED"),
        };
        let expected = Retirement::for_plan(&state, &plan)?;
        ensure!(
            Retirement::read(from)?.is_none_or(|mark| seal_started && mark == expected),
            "ROLE_RETIREMENT_CHANGED"
        );
        let digest = expected.plan;
        let journal = safe_child(&role.base, Path::new(&format!("copy-{digest}")))?;
        let mut report = self.copy_replica_inner(destination, &key, &plan, &journal, true)?;
        report["role"] = json!(state.id);
        report["source_paused"] = json!(true);
        Ok(report)
    }

    pub fn cancel_role_copy(&self, dir: &Path, key: &Path) -> Result<Value> {
        let from = self.store.as_ref();
        let role = Role::open(dir, false)?;
        let key = replicate::recovery_key(key)?;
        role.separate(&[from], &[&key])?;
        let mut state = role.read()?;
        ensure!(
            !matches!(state.phase, Phase::Sealing { .. }),
            "ROLE_CUTOVER_PENDING"
        );
        state.check_current(from)?;
        let Phase::Copying { destination } = &state.phase else {
            bail!("ROLE_NO_MIGRATION");
        };
        let plan = state.replica_plan(destination);
        replicate::check_snapshot(from, &key, &plan)?;
        // The target may retain an intent, seal and even an owner marker. None
        // of them grants publication. Never remove remote state during cancel.
        state.phase = Phase::Active;
        role.save(&state)?;
        state.status()
    }

    pub fn cutover_role(
        &self,
        destination: &Session,
        dir: &Path,
        key: &Path,
        trial: &Trial,
    ) -> Result<Value> {
        let from = self.store.as_ref();
        let to = destination.store.as_ref();
        replicate::check_distinct(from, to)?;
        let role = Role::open(dir, false)?;
        let key = replicate::recovery_key(key)?;
        role.separate(&[from, to], &[&key])?;
        let mut state = role.read()?;
        let (endpoint, seal_started) = match &state.phase {
            Phase::Copying { destination } => (destination.clone(), false),
            Phase::Sealing { destination } => (destination.clone(), true),
            _ => bail!("ROLE_NO_MIGRATION"),
        };
        endpoint.check(to)?;
        state.check_owner(from)?;
        ensure!(!exists(to, RETIRED)?, "ROLE_TARGET_RESERVED");
        state.inventory_matches(from, None)?;
        let encrypted = check_empty_dir(&trial.encrypted)?;
        let output = check_empty_dir(&trial.output)?;
        role.separate(&[from, to], &[&key, &encrypted, &output])?;
        ensure!(
            !encrypted.starts_with(&output)
                && !output.starts_with(&encrypted)
                && !key.starts_with(&encrypted)
                && !key.starts_with(&output),
            "ROLE_PATH_OVERLAP"
        );
        let plan = state.replica_plan(&endpoint);
        plan.check_stores(from, to)?;
        let retirement = Retirement::for_plan(&state, &plan)?;
        let existing_retirement = Retirement::read(from)?;
        ensure!(
            existing_retirement
                .as_ref()
                .is_none_or(|m| seal_started && m == &retirement),
            "ROLE_RETIREMENT_CHANGED"
        );
        ensure!(plan.points.contains_key(&trial.point), "ROLE_POINT_UNKNOWN");
        let verified = destination.verify_replica(&key, &plan)?;
        let received = destination.fetch_point(&encrypted, &key, &trial.point, Some(&plan))?;
        ensure!(received["verified"] == true, "ROLE_TRIAL_FAILED");
        let restored = Vault::open(&encrypted, &key)?.restore(&trial.point, &output, false)?;
        ensure!(restored["verified"] == true, "ROLE_TRIAL_FAILED");
        // Keep the old seal intact. A new owner record alone does not allow any
        // publication until the local state has atomically selected this target.
        if !exists(to, PUBLISH_OWNER)? {
            let capabilities = probe(to, Some(POINTS))?;
            ensure!(capabilities.can_publish, "PUBLISH_DISABLED");
            install_owner(to, &state.owner(&endpoint))?;
        } else {
            require_owner(to, &state.owner(&endpoint))?;
        }
        endpoint.check_seal(to)?;
        replicate::check_snapshot(to, &key, &plan)?;
        state.check_owner(from)?;
        replicate::check_snapshot(from, &key, &plan)?;
        if existing_retirement.is_none() {
            // Re-probe the old store before fencing it. This matters after a
            // credentials or provider change since adoption.
            let capabilities = probe(from, Some(POINTS))?;
            ensure!(capabilities.can_publish, "PUBLISH_DISABLED");
        }
        if !seal_started {
            // Persist possible dispatch before issuing the old store's PUT.
            // An absent marker after a timeout is not proof that the request
            // will never arrive. Forbid cancellation from this point onward.
            state.phase = Phase::Sealing {
                destination: endpoint.clone(),
            };
            role.save(&state)?;
        }
        retirement.seal(from)?;
        // If the process dies after this fence, the old endpoint stays retired.
        // Retry the same cutover. Neither endpoint permits writes until the
        // local state has completed the atomic switch.
        require_owner(to, &state.owner(&endpoint))?;
        endpoint.check_seal(to)?;
        replicate::exact_points(to, &plan.points)?;
        state.endpoints.push(endpoint);
        state.phase = Phase::Active;
        role.save(&state)?;
        let mut result = state.status()?;
        result["verified"] = json!(true);
        result["objects"] = verified["objects"].clone();
        result["trial"] = restored;
        result["readback_time"] = json!(pfs_core::now());
        Ok(result)
    }
}

pub struct Trial {
    pub point: String,
    pub encrypted: PathBuf,
    pub output: PathBuf,
}
