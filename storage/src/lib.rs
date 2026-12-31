//! Narrow immutable-object contract. Plugins see only opaque names and ciphertext.
use anyhow::{Context, Result, bail, ensure};
use pfs_core::{digest, full_hash, id, publish, safe_child};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
mod http;
mod multipart;
mod range;
mod replicate;
mod role;
mod sync_package;
mod transfer;
use http::Remote;
pub use pfs_core::vault::ReplicaPlan;
pub use range::PointReader;
pub use role::{RecoveryPin, Trial, role_status};
pub const S3_MULTIPART_MIN_BYTES: u64 = multipart::THRESHOLD;

pub const API: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub instance: String,
    pub plugin: String,
    pub root: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub binding_rev: u64,
}
impl Binding {
    pub fn fingerprint(&self) -> Result<String> {
        Ok(digest(serde_json::to_vec(self)?))
    }
    pub fn session(&self, credentials: Option<&str>) -> Result<Session> {
        ensure!(
            !self.instance.is_empty() && self.instance.len() <= 128,
            "UNKNOWN_INSTANCE"
        );
        let store: Box<dyn Store> = match self.plugin.as_str() {
            "local" => Box::new(Local::open(self)?),
            "webdav" | "s3" => Box::new(Remote::open(self, credentials)?),
            _ => bail!("UNSUPPORTED_PLUGIN"),
        };
        Ok(Session { store })
    }
}
#[derive(Serialize, Debug)]
pub struct Page {
    pub items: Vec<String>,
    pub cursor: Option<String>,
}
#[derive(Serialize, Debug)]
pub struct Stat {
    pub size: u64,
    pub etag: Option<String>,
    #[serde(skip)]
    stamp: Option<pfs_core::Stamp>,
}
trait Store {
    fn binding(&self) -> &Binding;
    fn multipart_s3(&self) -> Option<&Remote> {
        None
    }
    fn scope(&self) -> Result<String> {
        let mut b = self.binding().clone();
        b.binding_rev = 0;
        b.fingerprint()
    }
    fn location(&self) -> Location;
    fn stat(&self, key: &str) -> Result<Stat>;
    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<Page>;
    fn read_pinned(
        &self,
        key: &str,
        sink: &mut File,
        observed: &Stat,
        range: Option<(u64, u64)>,
    ) -> Result<()>;
    fn read(&self, key: &str, sink: &mut File, range: Option<(u64, u64)>) -> Result<()> {
        self.read_pinned(key, sink, &self.stat(key)?, range)
    }
    fn create(&self, key: &str, input: &Path) -> Result<()>;
    fn list(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let mut seen = BTreeSet::new();
        let mut cursor = None;
        let mut output = BTreeSet::new();
        loop {
            let page = self.list_page(prefix, cursor.as_deref(), limit)?;
            for item in page.items {
                ensure!(
                    item.starts_with(prefix) && output.insert(item),
                    "INCONSISTENT_LIST"
                );
            }
            cursor = page.cursor;
            let Some(next) = &cursor else {
                break;
            };
            ensure!(
                seen.len() < 100000 && seen.insert(next.clone()),
                "INVALID_CURSOR"
            );
        }
        Ok(output.into_iter().collect())
    }
}

enum Location {
    Local(PathBuf, String),
    Remote(url::Url),
}
impl Location {
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(a, x), Self::Local(b, y)) => {
                x == y || a.starts_with(b) || b.starts_with(a)
            }
            (Self::Remote(a), Self::Remote(b)) if a.origin() == b.origin() => {
                let a = a.path().to_ascii_lowercase();
                let b = b.path().to_ascii_lowercase();
                a.starts_with(&b) || b.starts_with(&a)
            }
            _ => false,
        }
    }
    fn contains_path(&self, path: &Path) -> bool {
        matches!(self, Self::Local(root, _) if path.starts_with(root) || root.starts_with(path))
    }
}
pub struct Session {
    store: Box<dyn Store>,
}
impl Session {
    pub fn stat(&self, key: &str) -> Result<Stat> {
        self.store.stat(key)
    }
    pub fn list(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        self.store.list(prefix, limit)
    }
    pub fn probe(&self) -> Result<Value> {
        ensure!(
            pfs_core::platform::DURABLE_STORAGE_WRITES,
            "UNSUPPORTED_STORAGE_WRITE"
        );
        let store = self.store.as_ref();
        let mut report = probe(store, None)?;
        if report.can_publish
            && let Some(s3) = store.multipart_s3()
        {
            report.multipart = Some(multipart::probe(s3)?);
        }
        Ok(serde_json::to_value(report)?)
    }
}
fn validate(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty()
            && key.len() <= 512
            && key.split('/').all(|s| !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
        "INVALID_OBJECT"
    );
    Ok(())
}
fn token(binding: &Binding, prefix: &str, value: &str) -> Result<String> {
    Ok(serde_json::to_string(&(
        binding.fingerprint()?,
        prefix,
        value,
    ))?)
}
fn parse_cursor(binding: &Binding, prefix: &str, cursor: Option<&str>) -> Result<Option<String>> {
    if let Some(cursor) = cursor {
        let (key, p, v): (String, String, String) = serde_json::from_str(cursor)?;
        ensure!(
            key == binding.fingerprint()? && prefix == p,
            "CURSOR_EXPIRED"
        );
        return Ok(Some(v));
    }
    Ok(None)
}
fn page(
    binding: &Binding,
    prefix: &str,
    cursor: Option<&str>,
    limit: usize,
    mut items: Vec<String>,
) -> Result<Page> {
    ensure!((1..=1000).contains(&limit), "INVALID_PAGE");
    items.sort();
    if let Some(start) = parse_cursor(binding, prefix, cursor)? {
        items.retain(|k| k > &start);
    }
    let next = if items.len() > limit {
        items.truncate(limit);
        Some(token(binding, prefix, items.last().unwrap())?)
    } else {
        None
    };
    Ok(Page {
        items,
        cursor: next,
    })
}
struct Local {
    binding: Binding,
    root: PathBuf,
    identity: String,
}
impl Local {
    fn open(binding: &Binding) -> Result<Self> {
        let mut root = pfs_core::platform::canonical(Path::new(&binding.root))?;
        if !binding.prefix.is_empty() {
            validate(&binding.prefix)?;
            root = safe_child(&root, Path::new(&binding.prefix))?;
        }
        let m = fs::metadata(&root)?;
        ensure!(m.is_dir(), "INVALID_ROOT");
        Ok(Self {
            binding: binding.clone(),
            identity: pfs_core::platform::identity_at(&root)?,
            root,
        })
    }
    fn path(&self, key: &str) -> Result<PathBuf> {
        validate(key)?;
        ensure!(
            self.root.canonicalize()? == self.root
                && pfs_core::platform::identity_at(&self.root)? == self.identity,
            "ROOT_CHANGED"
        );
        safe_child(&self.root, Path::new(key))
    }
}
impl Store for Local {
    fn binding(&self) -> &Binding {
        &self.binding
    }
    fn scope(&self) -> Result<String> {
        let mut b = self.binding.clone();
        b.binding_rev = 0;
        Ok(digest(serde_json::to_vec(&(
            b,
            &self.root,
            &self.identity,
        ))?))
    }
    fn location(&self) -> Location {
        Location::Local(self.root.clone(), self.identity.clone())
    }
    fn stat(&self, key: &str) -> Result<Stat> {
        let p = self.path(key)?;
        let stamp = pfs_core::Stamp::at(&p).map_err(|e| {
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                anyhow::anyhow!("NOT_FOUND")
            } else {
                e
            }
        })?;
        Ok(Stat {
            size: stamp.size,
            etag: None,
            stamp: Some(stamp),
        })
    }
    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<Page> {
        ensure!(prefix.ends_with('/'), "INVALID_PAGE");
        let dir = self.path(prefix.trim_end_matches('/'))?;
        let mut items = vec![];
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return page(&self.binding, prefix, cursor, limit, items);
            }
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            ensure!(entry.file_type()?.is_file(), "UNSUPPORTED_STORAGE_ENTRY");
            let key = format!(
                "{}{}",
                prefix,
                entry.file_name().to_str().context("INVALID_OBJECT")?
            );
            validate(&key)?;
            items.push(key);
        }
        page(&self.binding, prefix, cursor, limit, items)
    }
    fn read_pinned(
        &self,
        key: &str,
        sink: &mut File,
        observed: &Stat,
        range: Option<(u64, u64)>,
    ) -> Result<()> {
        let p = self.path(key)?;
        let stamp = observed.stamp.as_ref().context("INVALID_LOCAL_STAMP")?;
        let mut f = stamp.open(&p)?;
        let (offset, len) = range.unwrap_or((0, stamp.size));
        ensure!(
            offset <= stamp.size && len <= stamp.size - offset,
            "INVALID_RANGE"
        );
        f.seek(SeekFrom::Start(offset))?;
        ensure!(
            std::io::copy(&mut (&mut f).take(len), sink)? == len,
            "SHORT_READ"
        );
        stamp.check(&p, &f)
    }
    fn create(&self, key: &str, input: &Path) -> Result<()> {
        let path = self.path(key)?;
        if path.try_exists()? {
            bail!("PRECONDITION_FAILED");
        }
        pfs_core::private_dir(path.parent().context("INVALID_PATH")?)?;
        let result = publish(&path, |out| {
            std::io::copy(&mut File::open(input)?, out)?;
            Ok(())
        });
        if result.as_ref().is_err_and(|e| {
            e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
        }) {
            bail!("PRECONDITION_FAILED");
        }
        result
    }
}

fn check_readback(store: &dyn Store, key: &str, expected: &str) -> Result<()> {
    let mut dest = tempfile::tempfile()?;
    store.read(key, &mut dest, None)?;
    dest.rewind()?;
    let (len, hash) = full_hash(dest, || Ok(()))?;
    ensure!(
        hash == expected && store.stat(key)?.size == len,
        "INTEGRITY_FAILED"
    );
    Ok(())
}
#[derive(Serialize)]
struct Capabilities {
    plugin: String,
    instance: String,
    binding: String,
    plugin_api: u32,
    tested_at: i64,
    readback: bool,
    range: bool,
    conditional: bool,
    discovery: bool,
    commit_discovery: bool,
    quota: Option<u64>,
    delete: bool,
    can_publish: bool,
    residual: Vec<String>,
    errors: Vec<String>,
    multipart: Option<multipart::Capabilities>,
}
fn observed<T>(report: &mut Capabilities, step: &str, result: Result<T>) -> Option<T> {
    match result {
        Ok(output) => Some(output),
        Err(e) => {
            report.errors.push(format!("{step}: {e}"));
            None
        }
    }
}
/// Random, intentionally retained test objects. Record keys before requests may be dispatched.
fn probe(store: &dyn Store, commit_prefix: Option<&str>) -> Result<Capabilities> {
    let b = store.binding();
    let prefix = "probe/";
    let mut report = Capabilities {
        plugin: b.plugin.clone(),
        instance: b.instance.clone(),
        binding: b.fingerprint()?,
        plugin_api: API,
        tested_at: pfs_core::now(),
        readback: true,
        range: false,
        conditional: false,
        discovery: false,
        commit_discovery: commit_prefix.is_none(),
        quota: None,
        delete: false,
        can_publish: false,
        residual: vec![],
        errors: vec![],
        multipart: None,
    };
    let mut input = tempfile::NamedTempFile::new()?;
    let mut other = tempfile::NamedTempFile::new()?;
    let mut keys = vec![];
    let data = b"pfs-immutable-canary";
    other.write_all(b"second")?;
    for i in 0..3 {
        let bytes = if i == 0 { &[][..] } else { &data[..] };
        if i == 1 {
            input.write_all(bytes)?;
        }
        let key = format!("{prefix}{}.bin", id());
        report.residual.push(key.clone());
        let result = store
            .create(&key, input.path())
            .and_then(|_| check_readback(store, &key, &digest(bytes)));
        if observed(&mut report, "create/readback", result).is_none() {
            report.readback = false;
            return Ok(report);
        }
        keys.push(key);
    }
    let key = &keys[2];
    let mut slice = tempfile::tempfile()?;
    let range = store.read(key, &mut slice, Some((4, 9))).and_then(|_| {
        slice.rewind()?;
        let mut bytes = vec![];
        slice.read_to_end(&mut bytes)?;
        ensure!(bytes == data[4..13], "INVALID_RANGE");
        Ok(())
    });
    report.range = observed(&mut report, "range", range).is_some();
    let list = store.list(prefix, 2).and_then(|list| {
        ensure!(keys.iter().all(|k| list.contains(k)), "INCOMPLETE_LIST");
        Ok(())
    });
    report.discovery = observed(&mut report, "discover", list).is_some();
    let condition = match store.create(key, other.path()) {
        Err(e) if e.to_string() == "PRECONDITION_FAILED" => {
            check_readback(store, key, &digest(data))
        }
        Err(e) => Err(e),
        Ok(()) => Err(anyhow::anyhow!("CONDITION_IGNORED")),
    };
    report.conditional = observed(&mut report, "conditional", condition).is_some();
    if report.conditional
        && report.discovery
        && let Some(prefix) = commit_prefix
    {
        // Same collection and extension as commits, but never a valid point UUID.
        let key = format!("{prefix}probe-{}.bin", id());
        report.residual.push(key.clone());
        let result = store.create(&key, input.path()).and_then(|_| {
            check_readback(store, &key, &digest(data))?;
            ensure!(store.list(prefix, 100)?.contains(&key), "INCOMPLETE_LIST");
            Ok(())
        });
        report.commit_discovery = observed(&mut report, "commit discovery", result).is_some();
    }
    report.can_publish = report.conditional && report.discovery && report.commit_discovery;
    Ok(report)
}
