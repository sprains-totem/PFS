use super::*;
use anyhow::Context;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io::BufReader;

pub struct Catalog {
    pub(crate) db: Connection,
    pub home: PathBuf,
    _lock: OwnerLock,
}
#[derive(Default, Serialize, Debug)]
pub struct Scan {
    pub entries: u64,
    pub skipped: u64,
    pub errors: u64,
    pub reads: u64,
    pub bytes: u64,
    pub cached: u64,
    pub stale: u64,
    pub offline: u64,
    pub denied: u64,
    pub missing: u64,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Source {
    pub id: String,
    pub path: PathBuf,
    pub role: String,
    pub status: String,
    pub seen: i64,
    pub identity: String,
}
impl Catalog {
    pub fn open(dir: &Path) -> Result<Self> {
        let home = private_dir(dir)?;
        let lock = platform::open_state(&home.join("owner.lock"), true)?;
        if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Err(error).context("SPACE_BUSY");
            }
            return Err(error.into());
        }
        let lock = OwnerLock(lock);
        let path = safe_child(&home, Path::new("index.sqlite"))?;
        #[cfg(windows)]
        for name in [
            "index.sqlite",
            "index.sqlite-journal",
            "index.sqlite-wal",
            "index.sqlite-shm",
        ] {
            let state = safe_child(&home, Path::new(name))?;
            if state.try_exists()? {
                ensure!(
                    platform::private_access(&state, true)?,
                    "INSECURE_WINDOWS_ACL"
                );
                ensure!(Stamp::at(&state)?.links == 1, "UNSAFE_CATALOG_FILE");
            }
        }
        let db = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            matches!(version, 1 | protocol::CATALOG_VERSION)
                || version == 0
                    && db.query_row("SELECT count(*) FROM sqlite_master", [], |r| r
                        .get::<_, i64>(0))?
                        == 0,
            "UNSUPPORTED_CATALOG"
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-32768")?;
        if version < protocol::CATALOG_VERSION {
            let tx = db.unchecked_transaction()?;
            if version == 0 {
                tx.execute_batch(include_str!("schema.sql"))?;
            }
            tx.execute_batch(include_str!("archive_queue.sql"))?;
            tx.commit()?;
        }
        db.execute(
            "CREATE TABLE IF NOT EXISTS facet_cache(key TEXT PRIMARY KEY, data TEXT)",
            [],
        )?;
        db.execute("UPDATE jobs SET state='paused' WHERE state='running'", [])?;
        Ok(Self {
            db,
            home,
            _lock: lock,
        })
    }
    pub fn revision(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT rev FROM meta", [], |r| r.get(0))?)
    }
    pub(crate) fn bump(&self) -> Result<()> {
        self.db.execute("DELETE FROM facet_cache", [])?;
        self.db.execute("UPDATE meta SET rev=rev+1", [])?;
        Ok(())
    }
    pub fn sources(&self) -> Result<Vec<Source>> {
        Ok(self
            .db
            .prepare("SELECT id,path,role,status,seen,identity FROM roots ORDER BY path")?
            .query_map([], |r| {
                Ok(Source {
                    id: r.get(0)?,
                    path: PathBuf::from(r.get::<_, String>(1)?),
                    role: r.get(2)?,
                    status: r.get(3)?,
                    seen: r.get(4)?,
                    identity: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn attach(&self, p: &Path, backup: bool) -> Result<String> {
        let p = platform::canonical(p)?;
        let meta = fs::metadata(&p)?;
        ensure!(
            meta.is_dir() && !self.home.starts_with(&p) && !p.starts_with(&self.home),
            "SOURCE_OVERLAP"
        );
        self.guard_root(&p)?;
        let key = platform::identity_at(&p)?;
        let role = if backup { "backup" } else { "work" };
        let tx = self.db.unchecked_transaction()?;
        let result=tx.query_row("INSERT INTO roots VALUES(?1,?2,?3,?4,'pending',0)
         ON CONFLICT(path) DO UPDATE SET status='pending',role=CASE WHEN role='backup' THEN role ELSE excluded.role END
         WHERE identity=excluded.identity RETURNING id",params![id(),text(&p)?,key,role],|r|r.get(0)).context("ROOT_CHANGED")?;
        self.refresh()?;
        tx.commit()?;
        Ok(result)
    }
    pub fn disable(&self, root: &str) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        ensure!(
            tx.execute("UPDATE roots SET status='disabled' WHERE id=?", [root])? == 1,
            "UNKNOWN_ROOT"
        );
        self.refresh()?;
        tx.commit()?;
        Ok(())
    }
    pub fn jobs(&self) -> Result<Vec<Value>> {
        Ok(self.db.prepare("SELECT id,kind,state,started,progress FROM jobs ORDER BY id DESC LIMIT 30")?.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"kind":r.get::<_,String>(1)?,"state":r.get::<_,String>(2)?,"started":r.get::<_,i64>(3)?,"progress":r.get::<_,i64>(4)?})))?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn scan(&self, mut control: impl FnMut(u64) -> Result<()>) -> Result<Scan> {
        self.db.execute(
            "INSERT INTO jobs(kind,state,started) VALUES('scan','running',?)",
            [now()],
        )?;
        let generation = self.db.last_insert_rowid();
        let mut out = Scan::default();
        let result = (|| -> Result<()> {
            let tx = self.db.unchecked_transaction()?;
            for root in self
                .sources()?
                .into_iter()
                .filter(|s| s.status != "disabled")
            {
                self.walk(&root, generation, &mut out, &mut control)?;
            }
            self.refresh()?;
            self.queue_archive_observations(true, None)?;
            tx.commit()?;
            self.hash_candidates(generation, &mut out, &mut control)?;
            Ok(())
        })();
        let state = match &result {
            Ok(_) => "done",
            Err(e) if e.to_string() == "CANCELLED" => "cancelled",
            Err(e) if e.to_string() == "PAUSED" => "paused",
            Err(_) => "failed",
        };
        self.db.execute(
            "UPDATE jobs SET state=?,progress=? WHERE id=?",
            params![state, out.entries, generation],
        )?;
        result?;
        Ok(out)
    }
    fn walk(
        &self,
        root: &Source,
        generation: i64,
        out: &mut Scan,
        control: &mut impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let path = &root.path;
        let unavailable = match fs::symlink_metadata(path) {
            Ok(m)
                if m.is_dir()
                    && !platform::is_link(&m)
                    && platform::identity_at(path)
                        .is_ok_and(|identity| identity == root.identity)
                    && platform::canonical(path).ok().as_ref() == Some(path) =>
            {
                None
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some("denied"),
            _ => Some("offline"),
        };
        if let Some(status) = unavailable {
            if status == "offline" {
                out.offline += 1;
            } else {
                out.denied += 1;
            }
            self.db.execute(
                "UPDATE roots SET status=? WHERE id=?",
                params![status, root.id],
            )?;
            return Ok(());
        }
        let mut file=self.db.prepare_cached("INSERT INTO files(id,identity,size,stamp,links,modified,kind,ext,generation)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
            ON CONFLICT(identity) DO UPDATE SET size=?3,stamp=?4,links=?5,modified=?6,generation=?9,
            rev=rev+(stamp<>?4 OR size<>?3), hash=CASE WHEN stamp=?4 AND size=?3 THEN hash END,
            verified=CASE WHEN stamp=?4 AND size=?3 THEN verified END,
            taken=CASE WHEN stamp=?4 AND size=?3 THEN taken END,
            kind=CASE WHEN generation=?9 THEN kind ELSE ?7 END,ext=CASE WHEN generation=?9 THEN ext ELSE ?8 END
            RETURNING id")?;
        let mut entry=self.db.prepare_cached("INSERT INTO entries(root,path,name,asset,generation) VALUES(?,?,?,?,?)
            ON CONFLICT(root,path) DO UPDATE SET asset=excluded.asset,generation=excluded.generation,missing=0,name=excluded.name")?;
        let errors = out.errors;
        let mut dirs = vec![path.clone()];
        let mut denied = false;
        while let Some(dir) = dirs.pop() {
            control(out.entries)?;
            if platform::canonical(&dir).ok().as_ref() != Some(&dir) {
                out.errors += 1;
                continue;
            }
            if dir.join("vault.meta.json").try_exists().unwrap_or(true) {
                out.skipped += 1;
                continue;
            }
            let list = match fs::read_dir(&dir) {
                Ok(v) => v,
                Err(e) => {
                    out.errors += 1;
                    denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                    continue;
                }
            };
            for item in list {
                let Ok(item) = item else {
                    out.errors += 1;
                    continue;
                };
                let p = item.path();
                let name = item.file_name();
                let Some(name) = name.to_str() else {
                    out.skipped += 1;
                    continue;
                };
                if name.starts_with('.')
                    || name.eq_ignore_ascii_case("PAT.txt")
                    || p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pfskey"))
                {
                    out.skipped += 1;
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    out.errors += 1;
                    continue;
                };
                if platform::is_link(&meta) {
                    out.skipped += 1;
                    continue;
                }
                if meta.is_dir() {
                    dirs.push(p);
                    continue;
                }
                #[cfg(unix)]
                let captured = Stamp::from(&meta);
                #[cfg(windows)]
                let captured = Stamp::at(&p);
                let Ok(stamp) = captured else {
                    out.skipped += 1;
                    continue;
                };
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                let asset: String = file.query_row(
                    params![
                        id(),
                        stamp.key,
                        stamp.size,
                        stamp.changed,
                        stamp.links,
                        stamp.modified,
                        kind(&ext),
                        ext,
                        generation
                    ],
                    |r| r.get(0),
                )?;
                entry.execute(params![root.id, text(&p)?, name, asset, generation])?;
                out.entries += 1;
                if out.entries % 128 == 0 {
                    control(out.entries)?;
                }
            }
        }
        let status = if denied {
            out.denied += 1;
            "denied"
        } else if errors == out.errors {
            out.missing += self.db.execute(
                "UPDATE entries SET missing=1 WHERE root=? AND generation<>? AND missing=0",
                params![root.id, generation],
            )? as u64;
            "online"
        } else {
            "incomplete"
        };
        self.db.execute(
            "UPDATE roots SET status=?,seen=? WHERE id=?",
            params![status, now(), root.id],
        )?;
        Ok(())
    }
    fn hash_candidates(
        &self,
        generation: i64,
        out: &mut Scan,
        control: &mut impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        // Restrict I/O to online assets with peers of the same length.
        let mut q=self.db.prepare("WITH eligible AS MATERIALIZED (
            SELECT f.id,f.size,min(e.path) path FROM files f JOIN live e ON e.asset=f.id
            WHERE e.status='online' AND f.generation=?1 AND f.size>0 GROUP BY f.id)
            SELECT f.id,f.identity,f.size,f.stamp,f.links,f.modified,f.rev,f.hash,x.path FROM eligible x
            JOIN files f ON f.id=x.id WHERE x.size IN (SELECT size FROM eligible GROUP BY size HAVING count(*)>1)")?;
        let rows = q.query_map([generation], |r| {
            Ok((
                r.get::<_, String>(0)?,
                row_stamp(r, 1)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<String>>(7)?,
                PathBuf::from(r.get::<_, String>(8)?),
            ))
        })?;
        let tx = self.db.unchecked_transaction()?;
        let mut buf = 0;
        for row in rows {
            let (asset, stamp, rev, hash, p) = row?;
            if hash.is_some() {
                out.cached += 1;
                continue;
            }
            control(out.entries)?;
            let Ok(mut f) = stamp.open(&p) else {
                out.errors += 1;
                continue;
            };
            let result = full_hash(&mut f, || control(out.entries));
            let (size, digest) = match result {
                Ok(v) => v,
                Err(e) if e.is::<std::io::Error>() => {
                    out.errors += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            out.reads += 1;
            out.bytes += size;
            if size != stamp.size
                || stamp.check(&p, &f).is_err()
                || !self.accept_hash(&asset, generation, rev, &digest)?
            {
                out.stale += 1;
            }
            buf += 1;
            if buf % 128 == 0 {
                control(out.entries)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    fn accept_hash(&self, asset: &str, generation: i64, rev: i64, hash: &str) -> Result<bool> {
        Ok(self.db.prepare_cached("UPDATE files SET hash=?1,verified=?2 WHERE id=?3 AND generation=?4 AND rev=?5 AND hash IS NULL
         AND EXISTS(SELECT 1 FROM live WHERE asset=?3 AND status='online' AND generation=?4)")?.execute(params![hash,now(),asset,generation,rev])?==1)
    }
    pub fn enrich(&self) -> Result<u64> {
        let tx = self.db.unchecked_transaction()?;
        let mut count = 0;
        let mut st=self.db.prepare("SELECT f.id,identity,size,stamp,links,modified,min(e.path) FROM files f JOIN live e ON f.id=e.asset WHERE e.status='online' AND kind='图片' AND taken IS NULL GROUP BY f.id")?;
        for row in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                row_stamp(r, 1)?,
                PathBuf::from(r.get::<_, String>(6)?),
            ))
        })? {
            let (asset, stamp, p) = row?;
            let Ok(f) = stamp.open(&p) else {
                continue;
            };
            let date = exif::Reader::new()
                .read_from_container(&mut BufReader::new(&f))
                .ok()
                .and_then(|ex| {
                    let field = ex.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)?;
                    let exif::Value::Ascii(values) = &field.value else {
                        return None;
                    };
                    let raw = std::str::from_utf8(values.first()?).ok()?;
                    chrono::NaiveDateTime::parse_from_str(raw, "%Y:%m:%d %H:%M:%S")
                        .ok()
                        .map(|dt| dt.date().to_string())
                });
            if stamp.check(&p, &f).is_ok() {
                self.db.execute(
                    "UPDATE files SET taken=? WHERE id=?",
                    params![date.unwrap_or_default(), asset],
                )?;
                count += 1;
            }
        }
        if count > 0 {
            self.refresh()?;
            self.baseline_archive_observations()?;
        }
        tx.commit()?;
        Ok(count)
    }
    pub(crate) fn guard_root(&self, p: &Path) -> Result<()> {
        for row in self
            .db
            .prepare("SELECT root FROM projections")?
            .query_map([], |r| r.get::<_, String>(0))?
        {
            let s = PathBuf::from(row?);
            ensure!(!s.starts_with(p) && !p.starts_with(&s), "ARCHIVE_OVERLAP");
        }
        Ok(())
    }
    pub fn guard_output(&self, p: &Path) -> Result<()> {
        ensure!(
            p.is_absolute()
                && p.canonicalize()? == p
                && p.is_dir()
                && !p.starts_with(&self.home)
                && !self.home.starts_with(p),
            "INVALID_DESTINATION"
        );
        for s in self.sources()? {
            ensure!(
                !p.starts_with(&s.path) && !s.path.starts_with(p),
                "SOURCE_OVERLAP"
            );
        }
        Ok(())
    }
    pub fn original(&self, asset: &str) -> Result<PathBuf> {
        self.original_in(asset, None)
    }
    pub fn original_in(&self, asset: &str, root: Option<&str>) -> Result<PathBuf> {
        let (s,p)=self.db.query_row("SELECT identity,size,stamp,links,modified,path FROM files f JOIN live e ON e.asset=f.id WHERE f.id=?1 AND e.status='online' AND (?2 IS NULL OR e.root=?2) ORDER BY role DESC,path LIMIT 1",params![asset,root],|r|Ok((row_stamp(r,0)?,PathBuf::from(r.get::<_,String>(5)?)))).context("SOURCE_OFFLINE")?;
        s.open(&p)?;
        Ok(p)
    }
}
pub(crate) fn row_stamp(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Stamp> {
    Ok(Stamp {
        key: r.get(i)?,
        size: r.get(i + 1)?,
        changed: r.get(i + 2)?,
        links: r.get(i + 3)?,
        modified: r.get(i + 4)?,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn d12_late_result_is_discarded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("files");
        fs::create_dir(&root)?;
        let c = Catalog::open(&temp.path().join("home"))?;
        c.attach(&root, false)?;
        fs::write(root.join("a"), "one")?;
        fs::write(root.join("b"), "one")?;
        c.scan(|_| Ok(()))?;
        let (asset, generation, rev): (String, i64, i64) = c.db.query_row(
            "SELECT id,files.generation,rev FROM files JOIN entries ON id=asset WHERE name='a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        fs::write(root.join("a"), "two")?;
        c.scan(|_| Ok(()))?;
        assert!(!c.accept_hash(&asset, generation, rev, &digest("one"))?);
        assert_eq!(
            c.db.query_row("SELECT hash FROM files WHERE id=?", [&asset], |r| r
                .get::<_, String>(0))?,
            digest("two")
        );
        c.db.execute("UPDATE files SET hash=NULL WHERE id=?", [&asset])?;
        assert!(!c.accept_hash(&asset, generation, rev, &digest("one"))?);
        Ok(())
    }
}
