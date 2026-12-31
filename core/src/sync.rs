//! Transactional log for an explicitly designated publisher.
//!
//! This format is independent of the local source index. Transport and external
//! trust are separate concerns. A hash chain alone cannot authenticate its tip.
use crate::digest;
#[cfg(unix)]
use crate::private_dir;
use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use rusqlite::OpenFlags;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Deserializer, Serialize};
#[cfg(unix)]
use std::fs::{self, File};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

#[cfg(feature = "sync-crypto")]
pub mod package;
#[cfg(feature = "sync-crypto")]
pub mod replay;
pub mod worker;

pub const LOG_FORMAT: u32 = 1;
const MAX_ENTRIES: usize = 100_000;
const MAX_BATCH: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publisher {
    pub device: Uuid,
    pub host: Uuid,
    pub epoch: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub device: Uuid,
    pub host: Uuid,
}

impl Host {
    fn new() -> Self {
        Self {
            device: Uuid::new_v4(),
            host: Uuid::new_v4(),
        }
    }

    pub fn next_publisher(&self) -> Publisher {
        Publisher {
            device: self.device,
            host: self.host,
            epoch: Uuid::new_v4(),
        }
    }

    fn matches(&self, publisher: &Publisher) -> bool {
        self.device == publisher.device && self.host == publisher.host
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub epoch: Uuid,
    pub seq: i64,
    pub hash: String,
}
impl Position {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.epoch.get_version_num() == 4
                && self.seq >= 0
                && self.hash.len() == 64
                && self
                    .hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "INVALID_SYNC_POSITION"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: Uuid,
    pub parent: Option<Uuid>,
    pub name: String,
    pub directory: bool,
    pub name_rev: i64,
    pub parent_rev: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Genesis {
    pub format: u32,
    pub space_id: Uuid,
    pub publisher: Publisher,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub op_id: Uuid,
    pub space_id: Uuid,
    pub actor_device: Uuid,
    pub command_schema: u32,
    pub entity: String,
    pub entity_id: Uuid,
    pub kind: String,
    #[serde(
        default,
        deserialize_with = "revision",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_rev: Option<i64>,
    #[serde(
        default,
        deserialize_with = "revision",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_name_rev: Option<i64>,
    #[serde(
        default,
        deserialize_with = "revision",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_parent_rev: Option<i64>,
    pub payload_schema: u32,
    pub payload: BTreeMap<String, serde_json::Value>,
}

fn revision<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<i64>, D::Error> {
    i64::deserialize(d).map(Some)
}

fn encoded(v: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(v)?)
}

impl Request {
    fn validate_envelope(&self, space: Uuid) -> Result<()> {
        ensure!(self.space_id == space, "WRONG_SPACE");
        ensure!(
            !self.space_id.is_nil()
                && !self.op_id.is_nil()
                && !self.actor_device.is_nil()
                && !self.entity_id.is_nil(),
            "INVALID_SYNC_ID"
        );
        ensure!(encoded(self)?.len() <= 16_384, "REQUEST_TOO_LARGE");
        Ok(())
    }

    pub fn fingerprint(&self) -> Result<String> {
        // BTreeMap makes typed requests independent of JSON property order, even
        // when an unsupported payload must be retained for review.
        let payload = serde_json::to_value(self)?;
        let mut canonical = String::new();
        canonical_json(&payload, &mut canonical)?;
        Ok(digest(canonical))
    }
}

fn canonical_json(value: &serde_json::Value, out: &mut String) -> Result<()> {
    use serde_json::Value;
    match value {
        Value::Object(object) => {
            out.push('{');
            for (i, (k, v)) in object
                .iter()
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .enumerate()
            {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&encoded(k)?);
                out.push(':');
                canonical_json(v, out)?;
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(v, out)?;
            }
            out.push(']');
        }
        _ => out.push_str(&encoded(value)?),
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Decision {
    CommittedRemote {
        entry: Entry,
    },
    Conflict {
        code: String,
        current: Entry,
        other: Option<Uuid>,
    },
    Rejected {
        code: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Decision {
        request: Request,
        request_digest: String,
        decision: Decision,
    },
    Handoff {
        next: Publisher,
    },
    WorkerHandoff {
        next: Publisher,
        scope: String,
        queue: Vec<Request>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Commit {
    pub format: u32,
    pub space_id: Uuid,
    pub publisher: Publisher,
    pub seq: i64,
    pub parent: Position,
    pub event: Event,
}

impl Commit {
    pub fn position(&self) -> Result<Position> {
        let mut payload = String::new();
        canonical_json(&serde_json::to_value(self)?, &mut payload)?;
        Ok(Position {
            epoch: self.publisher.epoch,
            seq: self.seq,
            hash: digest(payload),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub op_id: Uuid,
    pub request: Request,
    pub request_digest: String,
    pub local_acceptance: &'static str,
    pub disposition: &'static str,
    pub terminal: Option<Decision>,
    pub position: Option<Position>,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub space_id: Uuid,
    pub publisher: Publisher,
    pub local: Host,
    pub position: Position,
    pub verified: Position,
    pub state: String,
    pub pending_count: i64,
}

pub struct Journal {
    db: Connection,
    _lock: crate::OwnerLock,
}

struct State {
    space: Uuid,
    active: Publisher,
    local: Host,
    head: Position,
    verified: Position,
    mode: String,
}

fn name_key(name: &str) -> String {
    name.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

impl Publisher {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.device.is_nil() && !self.host.is_nil() && self.epoch.get_version_num() == 4,
            "INVALID_PUBLISHER"
        );
        Ok(())
    }
}

impl Genesis {
    pub fn position(&self) -> Result<Position> {
        let mut stable = self.clone();
        stable.entries.sort_unstable_by_key(|e| e.id);
        Ok(Position {
            epoch: self.publisher.epoch,
            seq: 0,
            hash: digest(encoded(&stable)?),
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.format == LOG_FORMAT, "UNSUPPORTED_SYNC_LOG");
        ensure!(!self.space_id.is_nil(), "INVALID_SYNC_ID");
        self.publisher.validate()?;
        ensure!(
            (1..=MAX_ENTRIES).contains(&self.entries.len()),
            "INVALID_GENESIS"
        );
        let mut ids = BTreeMap::new();
        let mut names = BTreeSet::new();
        let mut roots = 0;
        for entry in &self.entries {
            ensure!(
                !entry.id.is_nil()
                    && valid_name(&entry.name)
                    && entry.name_rev == 0
                    && entry.parent_rev == 0
                    && ids.insert(entry.id, entry).is_none()
                    && names.insert((entry.parent, name_key(&entry.name))),
                "INVALID_GENESIS"
            );
            if entry.parent.is_none() {
                ensure!(entry.directory, "INVALID_GENESIS");
                roots += 1;
            }
        }
        ensure!(roots == 1, "INVALID_GENESIS");
        let mut complete = BTreeSet::new();
        for id in ids.keys() {
            let mut visits = BTreeSet::new();
            let mut id = *id;
            loop {
                if complete.contains(&id) {
                    break;
                }
                ensure!(visits.insert(id), "GENESIS_CYCLE");
                let Some(parent) = ids[&id].parent else {
                    break;
                };
                ensure!(
                    ids.get(&parent).is_some_and(|p| p.directory),
                    "INVALID_GENESIS_PARENT"
                );
                id = parent;
            }
            complete.append(&mut visits);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn checked_file(path: &Path, create: bool) -> Result<File> {
    use std::{
        fs::OpenOptions,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.permissions().mode() & 0o077 == 0,
        "INVALID_JOURNAL_FILE"
    );
    Ok(file)
}

#[cfg(windows)]
fn open(_: &Path, _: bool) -> Result<(Connection, crate::OwnerLock, String)> {
    anyhow::bail!("UNSUPPORTED_SYNC_JOURNAL")
}

#[cfg(unix)]
fn open(dir: &Path, create: bool) -> Result<(Connection, crate::OwnerLock, String)> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let home = if create {
        private_dir(dir)?
    } else {
        ensure!(
            fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()),
            "JOURNAL_NOT_INITIALIZED"
        );
        dir.canonicalize()?
    };
    let root = fs::metadata(&home)?;
    ensure!(
        root.uid() == unsafe { libc::geteuid() } && root.permissions().mode() & 0o077 == 0,
        "INSECURE_JOURNAL_HOME"
    );
    let lock = checked_file(&home.join("sync-owner.lock"), create)?;
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(error).context("SYNC_JOURNAL_BUSY");
        }
        return Err(error).context("SYNC_LOCK_FAILED");
    }
    let lock = crate::OwnerLock(lock);
    let path = home.join("sync.sqlite");
    let file = checked_file(&path, create)?;
    // Device numbers can be renumbered at boot. Inodes and birth timestamps
    // bind this journal to its original files without depending on mount order.
    let file_id = |m: fs::Metadata| (m.ino(), m.created().ok());
    let location = encoded(&(
        &home,
        file_id(root),
        file_id(file.metadata()?),
        file_id(lock.0.metadata()?),
    ))?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    Ok((db, lock, location))
}

fn configure(db: &Connection) -> Result<()> {
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    Ok(())
}

fn uuid(s: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn publisher(row: &rusqlite::Row, offset: usize) -> rusqlite::Result<Publisher> {
    Ok(Publisher {
        device: uuid(row.get(offset)?)?,
        host: uuid(row.get(offset + 1)?)?,
        epoch: uuid(row.get(offset + 2)?)?,
    })
}

fn read_position(row: &rusqlite::Row, offset: usize) -> rusqlite::Result<Position> {
    Ok(Position {
        epoch: uuid(row.get(offset)?)?,
        seq: row.get(offset + 1)?,
        hash: row.get(offset + 2)?,
    })
}

fn state(db: &Connection) -> Result<State> {
    Ok(db.query_row(
        "SELECT space,device,host,epoch,head_epoch,head_seq,head_hash,verified_epoch,verified_seq,verified_hash,mode,local_device,local_host FROM publisher_state WHERE id=1",
        [], |row| Ok(State { space: uuid(row.get(0)?)?, active: publisher(row, 1)?, head: read_position(row, 4)?, verified: read_position(row, 7)?, mode: row.get(10)?, local: Host { device: uuid(row.get(11)?)?, host: uuid(row.get(12)?)? } })
    )?)
}

fn row_entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: uuid(row.get(0)?)?,
        parent: row.get::<_, Option<String>>(1)?.map(uuid).transpose()?,
        name: row.get(2)?,
        directory: row.get(3)?,
        name_rev: row.get(4)?,
        parent_rev: row.get(5)?,
    })
}

fn entry(db: &Connection, id: Uuid) -> Result<Option<Entry>> {
    Ok(db
        .query_row(
            "SELECT id,parent,name,directory,name_rev,parent_rev FROM sync_entries WHERE id=?",
            [id.to_string()],
            row_entry,
        )
        .optional()?)
}

fn expected_revisions(
    request: &Request,
) -> std::result::Result<(Option<i64>, Option<i64>), &'static str> {
    let positive = |n: Option<i64>| n.is_some_and(|n| n >= 0);
    if request.entity != "entry" {
        return Err("UNSUPPORTED_ENTITY");
    }
    match (
        request.command_schema,
        request.payload_schema,
        request.kind.as_str(),
    ) {
        (1, 1, "entry.rename")
            if positive(request.base_rev)
                && request.expected_name_rev.is_none()
                && request.expected_parent_rev.is_none() =>
        {
            Ok((request.base_rev, None))
        }
        (1, 1, "entry.rename") => Err("INVALID_EXPECTED_REVISION"),
        (1, _, _) => Err("UNSUPPORTED_COMMAND_SCHEMA"),
        (2, 2, "entry.rename")
            if request.base_rev.is_none()
                && positive(request.expected_name_rev)
                && request.expected_parent_rev.is_none() =>
        {
            Ok((request.expected_name_rev, None))
        }
        (2, 2, "entry.reparent")
            if request.base_rev.is_none()
                && request.expected_name_rev.is_none()
                && positive(request.expected_parent_rev) =>
        {
            Ok((None, request.expected_parent_rev))
        }
        (2, 2, "entry.update")
            if request.base_rev.is_none()
                && positive(request.expected_name_rev)
                && positive(request.expected_parent_rev) =>
        {
            Ok((request.expected_name_rev, request.expected_parent_rev))
        }
        (2, 2, "entry.rename" | "entry.reparent" | "entry.update") => {
            Err("INVALID_EXPECTED_REVISION")
        }
        (2, 2, _) => Err("UNSUPPORTED_COMMAND"),
        (2, _, _) => Err("UNSUPPORTED_PAYLOAD_SCHEMA"),
        _ => Err("UNSUPPORTED_COMMAND_SCHEMA"),
    }
}

fn decide(tx: &Transaction<'_>, request: &Request) -> Result<Decision> {
    let reject = |code: &str| Ok(Decision::Rejected { code: code.into() });
    let (name_rev, parent_rev) = match expected_revisions(request) {
        Ok(v) => v,
        Err(code) => return reject(code),
    };
    if request.payload.len() != usize::from(name_rev.is_some()) + usize::from(parent_rev.is_some())
    {
        return reject("INVALID_PAYLOAD");
    }
    let name = if name_rev.is_some() {
        let Some(name) = request
            .payload
            .get("name")
            .and_then(serde_json::Value::as_str)
        else {
            return reject("INVALID_PAYLOAD");
        };
        if !valid_name(name) {
            return reject("INVALID_NAME");
        }
        Some(name)
    } else {
        None
    };
    let parent = if parent_rev.is_some() {
        let Some(parent) = request
            .payload
            .get("parent_entry_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .filter(|p| !p.is_nil())
        else {
            return reject("INVALID_PARENT");
        };
        Some(parent)
    } else {
        None
    };
    let Some(current) = entry(tx, request.entity_id)? else {
        return reject("UNKNOWN_ENTRY");
    };
    if current.parent.is_none() {
        return reject("ROOT_IMMUTABLE");
    }
    let conflict = |code: &str, other| {
        Ok(Decision::Conflict {
            code: code.into(),
            current: current.clone(),
            other,
        })
    };
    if name_rev.is_some_and(|r| r != current.name_rev) {
        return conflict("NAME_REV_CONFLICT", None);
    }
    if parent_rev.is_some_and(|r| r != current.parent_rev) {
        return conflict("PARENT_REV_CONFLICT", None);
    }
    let mut next = current.clone();
    if let Some(parent) = parent {
        if !entry(tx, parent)?.is_some_and(|p| p.directory) {
            return reject("INVALID_PARENT");
        }
        // UNION terminates even if the local database was modified outside the application.
        if current.directory && tx.query_row(
            "WITH RECURSIVE ancestors(id) AS (SELECT ?1 UNION SELECT e.parent FROM sync_entries e JOIN ancestors a ON e.id=a.id WHERE e.parent IS NOT NULL) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",
            params![parent.to_string(),current.id.to_string()], |row| row.get::<_,bool>(0))? {
            return conflict("DIRECTORY_CYCLE", Some(parent));
        }
        if Some(parent) != current.parent {
            next.parent = Some(parent);
            next.parent_rev = next
                .parent_rev
                .checked_add(1)
                .context("REVISION_EXHAUSTED")?;
        }
    }
    if let Some(name) = name.filter(|name| *name != current.name) {
        next.name = name.to_owned();
        next.name_rev = next.name_rev.checked_add(1).context("REVISION_EXHAUSTED")?;
    }
    let other = tx
        .query_row(
            "SELECT id FROM sync_entries WHERE parent=?1 AND name_key=?2 AND id<>?3",
            params![
                next.parent.map(|id| id.to_string()),
                name_key(&next.name),
                next.id.to_string()
            ],
            |r| uuid(r.get(0)?),
        )
        .optional()?;
    if let Some(other) = other {
        return conflict("DESTINATION_NAME_CONFLICT", Some(other));
    }
    Ok(Decision::CommittedRemote { entry: next })
}

fn update_entry(tx: &Transaction<'_>, e: &Entry) -> Result<()> {
    ensure!(tx.execute("UPDATE sync_entries SET parent=?2,name=?3,name_key=?4,name_rev=?5,parent_rev=?6 WHERE id=?1",
        params![e.id.to_string(), e.parent.map(|p| p.to_string()), e.name, name_key(&e.name), e.name_rev, e.parent_rev])? == 1,
        "MISSING_EVENT_ENTRY");
    Ok(())
}

fn op_digest(db: &Connection, op: Uuid) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT request_digest FROM sync_operations WHERE id=?1",
            [op.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}

fn accept(tx: &Transaction<'_>, request: &Request, hash: &str, kind: &str) -> Result<()> {
    if let Some(stored) = op_digest(tx, request.op_id)? {
        ensure!(stored == hash, "OP_ID_DIGEST_CONFLICT");
    } else {
        tx.execute("INSERT INTO sync_operations(id,request_digest,request_json,acceptance) VALUES(?1,?2,?3,?4)",
            params![request.op_id.to_string(), hash, encoded(request)?, kind])?;
    }
    Ok(())
}

fn set_verified(tx: &Transaction<'_>, p: &Position) -> Result<()> {
    ensure!(tx.execute("UPDATE publisher_state SET verified_epoch=?1,verified_seq=?2,verified_hash=?3 WHERE id=1 AND verified_seq<=?2",
        params![p.epoch.to_string(),p.seq,p.hash])? == 1, "VERIFIED_POSITION_CHANGED");
    Ok(())
}

fn insert_event(tx: &Transaction<'_>, state: &State, commit: &Commit) -> Result<Position> {
    ensure!(
        commit.format == LOG_FORMAT
            && commit.space_id == state.space
            && commit.publisher == state.active
            && commit.seq
                == state
                    .head
                    .seq
                    .checked_add(1)
                    .context("SEQUENCE_EXHAUSTED")?
            && commit.parent == state.head,
        "UNEXPECTED_COMMIT"
    );
    let p = commit.position()?;
    tx.execute(
        "INSERT INTO sync_commits(epoch,seq,hash,commit_json) VALUES(?1,?2,?3,?4)",
        params![p.epoch.to_string(), p.seq, p.hash, encoded(commit)?],
    )?;
    let mut active = state.active.clone();
    let mut mode = state.mode.as_str();
    match &commit.event {
        Event::Decision {
            request,
            request_digest,
            decision,
        } => {
            request.validate_envelope(state.space)?;
            ensure!(
                request.fingerprint()? == *request_digest,
                "REQUEST_DIGEST_MISMATCH"
            );
            accept(tx, request, request_digest, "received_by_publisher")?;
            ensure!(
                decide(tx, request)? == *decision,
                "DECISION_DOES_NOT_REPLAY"
            );
            if let Decision::CommittedRemote { entry } = decision {
                update_entry(tx, entry)?;
            }
            ensure!(tx.execute("UPDATE sync_operations SET terminal_json=?2, epoch=?3, seq=?4 WHERE id=?1 AND seq IS NULL",
                params![request.op_id.to_string(), encoded(decision)?, p.epoch.to_string(), p.seq])? == 1,
                "OPERATION_ALREADY_DECIDED");
        }
        Event::Handoff { next } | Event::WorkerHandoff { next, .. } => {
            if let Event::WorkerHandoff { scope, queue, .. } = &commit.event {
                worker::apply_handoff_queue(tx, state.space, scope, queue)?;
            }
            next.validate()?;
            ensure!(
                tx.execute(
                    "INSERT OR IGNORE INTO publisher_epochs VALUES(?1,?2,?3,?4)",
                    params![
                        next.epoch.to_string(),
                        next.device.to_string(),
                        next.host.to_string(),
                        p.seq
                    ]
                )? == 1,
                "EPOCH_ALREADY_USED"
            );
            active = next.clone();
            if mode == "active" {
                mode = "stopped";
            }
        }
    };
    ensure!(tx.execute(
        "UPDATE publisher_state SET device=?1,host=?2,epoch=?3,head_epoch=?4,head_seq=?5,head_hash=?6,mode=?7 WHERE id=1 AND epoch=?8 AND head_seq=?9 AND head_hash=?10 AND mode=?11",
        params![active.device.to_string(),active.host.to_string(),active.epoch.to_string(), p.epoch.to_string(),p.seq,p.hash,mode,
            state.active.epoch.to_string(),state.head.seq,state.head.hash,state.mode])? == 1,
        "PUBLISHER_HIGH_WATER_CHANGED");
    Ok(p)
}

fn batch_positions(after: &Position, commits: &[Commit], space: Uuid) -> Result<Vec<Position>> {
    after.validate()?;
    ensure!(
        !commits.is_empty() && commits.len() <= MAX_BATCH,
        "INVALID_SYNC_BATCH"
    );
    let mut parent = after.clone();
    let mut positions = Vec::with_capacity(commits.len());
    for commit in commits {
        ensure!(
            commit.format == LOG_FORMAT && commit.space_id == space,
            "UNEXPECTED_COMMIT"
        );
        commit.publisher.validate()?;
        if let Event::Decision { request, .. } = &commit.event {
            request.validate_envelope(space)?;
        }
        ensure!(
            commit.parent == parent && Some(commit.seq) == parent.seq.checked_add(1),
            "COMMIT_BATCH_DISCONTINUITY"
        );
        parent = commit.position()?;
        positions.push(parent.clone());
    }
    Ok(positions)
}

fn known_at(db: &Connection, seq: i64) -> Result<Option<Position>> {
    if seq == 0 {
        let json: String = db.query_row("SELECT genesis_json FROM publisher_state", [], |row| {
            row.get(0)
        })?;
        return Ok(Some(serde_json::from_str::<Genesis>(&json)?.position()?));
    }
    Ok(db
        .query_row(
            "SELECT epoch,seq,hash FROM sync_commits WHERE seq=?1",
            [seq],
            |r| read_position(r, 0),
        )
        .optional()?)
}

fn receipt(db: &Connection, op: Uuid) -> Result<Option<Receipt>> {
    let row = db.query_row(
        "SELECT o.request_json,o.request_digest,o.acceptance,o.terminal_json,c.epoch,c.seq,c.hash,
        CASE WHEN c.seq<=s.verified_seq THEN 1 ELSE 0 END,s.mode
        FROM sync_operations o JOIN publisher_state s LEFT JOIN sync_commits c ON c.epoch=o.epoch AND c.seq=o.seq WHERE o.id=?",
        [op.to_string()], |row| {
            let verified: bool = row.get(7)?;
            Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,String>(2)?,
                if verified { Some((row.get::<_,String>(3)?, read_position(row, 4)?)) } else { None },
                row.get::<_,String>(8)?))
        }).optional()?;
    let Some((request, hash, acceptance, terminal, mode)) = row else {
        return Ok(None);
    };
    let request = serde_json::from_str(&request)?;
    let (decision, position) = terminal
        .map(|(json, p)| -> Result<_> {
            Ok((Some(serde_json::from_str::<Decision>(&json)?), Some(p)))
        })
        .transpose()?
        .unwrap_or_default();
    Ok(Some(Receipt {
        op_id: op,
        request,
        request_digest: hash,
        local_acceptance: if acceptance == "pending_publish" {
            "pending_publish"
        } else {
            "received_by_publisher"
        },
        disposition: match decision {
            Some(Decision::CommittedRemote { .. }) => "committed_remote",
            Some(Decision::Conflict { .. }) => "conflict",
            Some(Decision::Rejected { .. }) => "rejected",
            None if mode == "needs_review" => "needs_review",
            None => "pending_publish",
        },
        terminal: decision,
        position,
    }))
}

impl Journal {
    /// Create a new space with fresh identity. Importing genesis never grants
    /// publishing rights to an existing space.
    pub fn bootstrap(dir: &Path, entries: Vec<Entry>) -> Result<(Self, Genesis)> {
        let local = Host::new();
        let genesis = Genesis {
            format: LOG_FORMAT,
            space_id: Uuid::new_v4(),
            publisher: local.next_publisher(),
            entries,
        };
        let pinned = genesis.position()?;
        let journal = Self::initialize(dir, &genesis, &pinned, local)?;
        Ok((journal, genesis))
    }

    /// Initialize against an independently verified genesis. No existing journal is overwritten.
    pub fn join(dir: &Path, genesis: &Genesis, pinned: &Position) -> Result<Self> {
        Self::initialize(dir, genesis, pinned, Host::new())
    }

    fn initialize(dir: &Path, genesis: &Genesis, pinned: &Position, local: Host) -> Result<Self> {
        genesis.validate()?;
        ensure!(pinned == &genesis.position()?, "GENESIS_PIN_MISMATCH");
        let (mut db, lock, location) = open(dir, true)?;
        ensure!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))? == 0
                && db.query_row("SELECT count(*) FROM sqlite_master", [], |r| r
                    .get::<_, u64>(0))?
                    == 0,
            "JOURNAL_ALREADY_INITIALIZED"
        );
        configure(&db)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("sync.sql"))?;
        let p = &genesis.publisher;
        tx.execute(
            "INSERT INTO publisher_state VALUES(1,?1,?2,?3,?4,?4,0,?5,?4,0,?5,?6,?7,NULL,?8,?9,?10)",
            params![
                genesis.space_id.to_string(),
                p.device.to_string(),
                p.host.to_string(),
                p.epoch.to_string(),
                pinned.hash,
                if local.matches(p) { "active" } else { "follower" },
                encoded(genesis)?,
                local.device.to_string(),
                local.host.to_string(),
                location
            ],
        )?;
        tx.execute(
            "INSERT INTO publisher_epochs VALUES(?1,?2,?3,0)",
            params![
                p.epoch.to_string(),
                p.device.to_string(),
                p.host.to_string()
            ],
        )?;
        {
            let mut stmt = tx.prepare("INSERT INTO sync_entries VALUES(?1,?2,?3,?4,?5,0,0)")?;
            for e in &genesis.entries {
                stmt.execute(params![
                    e.id.to_string(),
                    e.parent.map(|p| p.to_string()),
                    e.name,
                    name_key(&e.name),
                    e.directory
                ])?;
            }
        }
        tx.commit()?;
        Ok(Self { db, _lock: lock })
    }

    pub fn open(dir: &Path) -> Result<Self> {
        let (db, lock, location) = open(dir, false)?;
        ensure!(
            matches!(
                db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))?,
                LOG_FORMAT | worker::JOURNAL_VERSION
            ),
            "UNSUPPORTED_SYNC_LOG"
        );
        let s = state(&db)?;
        let original: String =
            db.query_row("SELECT location FROM publisher_state WHERE id=1", [], |r| {
                r.get(0)
            })?;
        ensure!(location == original, "JOURNAL_LOCATION_CHANGED");
        ensure!(
            s.mode != "active" || s.local.matches(&s.active),
            "INVALID_LOCAL_PUBLISHER"
        );
        configure(&db)?;
        ensure!(
            known_at(&db, s.head.seq)?.as_ref() == Some(&s.head)
                && known_at(&db, s.verified.seq)?.as_ref() == Some(&s.verified),
            "INVALID_JOURNAL_HIGH_WATER"
        );
        Ok(Self { db, _lock: lock })
    }

    pub fn status(&self) -> Result<Status> {
        let s = state(&self.db)?;
        let pending_count = self.db.query_row(
            "SELECT count(*) FROM sync_operations WHERE seq IS NULL OR seq>?1",
            [s.verified.seq],
            |r| r.get(0),
        )?;
        Ok(Status {
            space_id: s.space,
            publisher: s.active,
            local: s.local,
            position: s.head,
            verified: s.verified,
            state: s.mode,
            pending_count,
        })
    }

    pub fn entry(&self, id: Uuid) -> Result<Option<Entry>> {
        let state = state(&self.db)?;
        ensure!(state.head == state.verified, "UNVERIFIED_VIEW");
        entry(&self.db, id)
    }
    pub fn receipt(&self, op: Uuid) -> Result<Option<Receipt>> {
        receipt(&self.db, op)
    }

    pub fn pending_request(&self, op: Uuid) -> Result<Request> {
        let receipt = self.receipt(op)?.context("MISSING_RECEIPT")?;
        ensure!(
            receipt.local_acceptance == "pending_publish"
                && receipt.disposition == "pending_publish",
            "REQUEST_NOT_QUEUED"
        );
        Ok(receipt.request)
    }
    pub fn genesis(&self) -> Result<Genesis> {
        let json: String = self.db.query_row(
            "SELECT genesis_json FROM publisher_state WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&json)?)
    }

    /// The caller is responsible for encrypting outgoing commits and treating
    /// their decisions as unverified until publication has been confirmed.
    pub fn export_batch(&self, after: &Position, limit: usize) -> Result<Vec<Commit>> {
        ensure!((1..=MAX_BATCH).contains(&limit), "INVALID_SYNC_BATCH_LIMIT");
        let s = state(&self.db)?;
        ensure!(s.mode != "needs_review", "SYNC_EXPORT_BLOCKED");
        ensure!(
            after.seq <= s.head.seq && known_at(&self.db, after.seq)?.as_ref() == Some(after),
            "COMMIT_PIN_MISMATCH"
        );
        let through = if worker::bound(&self.db)? {
            s.verified.seq
        } else if s.mode == "active" && s.local.matches(&s.active) {
            s.head.seq
        } else if s.mode == "stopped" {
            let retired: Option<i64> = self.db.query_row(
                "SELECT retired_seq FROM publisher_state WHERE id=1",
                [],
                |r| r.get(0),
            )?;
            retired.unwrap_or(0).max(s.verified.seq)
        } else {
            s.verified.seq
        };
        let mut stmt = self.db.prepare(
            "SELECT commit_json FROM sync_commits WHERE seq>?1 AND seq<=?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![after.seq, through, limit], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn pending(&self, after: i64, limit: usize) -> Result<Vec<(i64, Receipt)>> {
        ensure!(
            after >= 0 && (1..=MAX_BATCH).contains(&limit),
            "INVALID_SYNC_PAGE"
        );
        let mut stmt = self.db.prepare(
            "SELECT o.rowid,o.id FROM sync_operations o JOIN publisher_state s
             WHERE o.acceptance='pending_publish' AND o.rowid>?1 AND (o.seq IS NULL OR o.seq>s.verified_seq)
             ORDER BY o.rowid LIMIT ?2"
        )?;
        let rows = stmt.query_map(params![after, limit], |r| Ok((r.get(0)?, uuid(r.get(1)?)?)))?;
        rows.map(|row| {
            let (cursor, op_id) = row?;
            Ok((cursor, self.receipt(op_id)?.context("MISSING_RECEIPT")?))
        })
        .collect()
    }

    #[cfg(all(test, unix))]
    fn commit(&self, seq: i64) -> Result<Option<Commit>> {
        let data = self
            .db
            .query_row(
                "SELECT commit_json FROM sync_commits WHERE seq=?",
                [seq],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        data.map(|data| Ok(serde_json::from_str(&data)?))
            .transpose()
    }

    pub fn enqueue(&mut self, request: &Request) -> Result<Receipt> {
        worker::require_unbound(&self.db)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        request.validate_envelope(s.space)?;
        ensure!(request.actor_device == s.local.device, "WRONG_LOCAL_DEVICE");
        accept(&tx, request, &request.fingerprint()?, "pending_publish")?;
        tx.commit()?;
        self.receipt(request.op_id)?.context("MISSING_RECEIPT")
    }

    pub fn adjudicate(&mut self, request: Request) -> Result<Receipt> {
        worker::require_unbound(&self.db)?;
        let op = request.op_id;
        self.adjudicate_commit(request)?;
        self.receipt(op)?.context("MISSING_RECEIPT")
    }

    fn adjudicate_commit(&mut self, request: Request) -> Result<Commit> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let commit = Self::adjudicate_in(&tx, request)?;
        tx.commit()?;
        Ok(commit)
    }

    fn adjudicate_in(tx: &Transaction<'_>, request: Request) -> Result<Commit> {
        let s = state(tx)?;
        request.validate_envelope(s.space)?;
        let request_digest = request.fingerprint()?;
        if let Some(stored) = op_digest(tx, request.op_id)? {
            ensure!(stored == request_digest, "OP_ID_DIGEST_CONFLICT");
            if let Some(data) = tx.query_row(
                "SELECT c.commit_json FROM sync_operations o JOIN sync_commits c ON c.epoch=o.epoch AND c.seq=o.seq WHERE o.id=?1",
                [request.op_id.to_string()], |r|r.get::<_,String>(0)).optional()? {
                return Ok(serde_json::from_str(&data)?);
            }
        }
        ensure!(
            s.mode == "active" && s.local.matches(&s.active),
            "NOT_DESIGNATED_PUBLISHER"
        );
        let decision = decide(tx, &request)?;
        let commit = Commit {
            format: LOG_FORMAT,
            space_id: s.space,
            publisher: s.active.clone(),
            seq: s.head.seq.checked_add(1).context("SEQUENCE_EXHAUSTED")?,
            parent: s.head.clone(),
            event: Event::Decision {
                request,
                request_digest,
                decision,
            },
        };
        insert_event(tx, &s, &commit)?;
        Ok(commit)
    }
}

impl Journal {
    /// Accept a batch whose terminal position came from an independent trust
    /// channel. The transport itself must never be treated as that channel.
    pub fn apply_pinned(&mut self, commits: &[Commit], pinned: &Position) -> Result<()> {
        pinned.validate()?;
        // Authenticate the complete path to the pinned tip before comparing
        // earlier entries for equivocation.
        let first = commits.first().context("INVALID_SYNC_BATCH")?;
        let positions = batch_positions(&first.parent, commits, state(&self.db)?.space)?;
        self.apply_authenticated(&first.parent, commits, positions, pinned, false)
    }

    fn apply_authenticated(
        &mut self,
        after: &Position,
        commits: &[Commit],
        positions: Vec<Position>,
        pinned: &Position,
        current: bool,
    ) -> Result<()> {
        ensure!(
            positions.len() == commits.len() && positions.last() == Some(pinned),
            "COMMIT_PIN_MISMATCH"
        );
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let original = state(&tx)?;
        ensure!(original.mode != "needs_review", "SYNC_APPLY_BLOCKED");
        match known_at(&tx, after.seq)? {
            Some(local) if local != *after => {
                drop(tx);
                self.record_evidence(after, "SYNC_FORK", None)?;
                bail!("SYNC_FORK");
            }
            None => bail!("UNKNOWN_REPLAY_BASE"),
            Some(_) => {}
        }

        // Compare all overlapping events before mutating the journal. A fork
        // takes precedence over a current-tip rollback at an older position.
        for (commit, position) in commits.iter().zip(&positions) {
            if position.seq > original.head.seq {
                break;
            }
            if known_at(&tx, position.seq)?.as_ref() != Some(position) {
                drop(tx);
                self.record_evidence(position, "SYNC_FORK", Some(commit))?;
                bail!("SYNC_FORK");
            }
        }
        if current && pinned.seq < original.verified.seq {
            drop(tx);
            self.record_evidence(pinned, "COMMIT_ROLLBACK", None)?;
            bail!("COMMIT_ROLLBACK");
        }
        if original.mode == "active" && pinned.seq > original.verified.seq {
            if current && pinned.seq > original.head.seq {
                drop(tx);
                self.record_evidence(pinned, "UNEXPECTED_REMOTE_ADVANCE", None)?;
                bail!("UNEXPECTED_REMOTE_ADVANCE");
            }
            if current || pinned.seq > original.head.seq {
                bail!("SYNC_APPLY_BLOCKED");
            }
        }
        ensure!(
            !worker::bound(&tx)? || pinned.seq <= original.verified.seq,
            "WORKER_PUBLISHER_BOUND"
        );
        for commit in commits
            .iter()
            .filter(|commit| commit.seq > original.head.seq)
        {
            insert_event(&tx, &state(&tx)?, commit)?;
        }
        ensure!(
            known_at(&tx, pinned.seq)?.as_ref() == Some(pinned),
            "COMMIT_PIN_MISMATCH"
        );
        // Exact historical replays do not rewind even if the trust pin is old.
        if original.mode != "active" && pinned.seq > original.verified.seq {
            set_verified(&tx, pinned)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn record_evidence(
        &mut self,
        p: &Position,
        reason: &str,
        commit: Option<&Commit>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO sync_evidence VALUES(?1,?2,?3,?4,?5)",
            params![
                p.epoch.to_string(),
                p.seq,
                p.hash,
                reason,
                commit.map(encoded).transpose()?
            ],
        )?;
        ensure!(
            tx.execute(
                "UPDATE publisher_state SET mode='needs_review' WHERE id=1",
                []
            )? == 1,
            "MISSING_PUBLISHER"
        );
        tx.commit()?;
        Ok(())
    }

    /// Check what an explicitly trusted current tip claims. Historical replay
    /// must go through apply_pinned with the exact events.
    pub fn check_remote_tip(&mut self, pinned: &Position) -> Result<()> {
        pinned.validate()?;
        let s = state(&self.db)?;
        ensure!(s.mode != "needs_review", "SYNC_APPLY_BLOCKED");
        if pinned.seq < s.verified.seq {
            self.record_evidence(pinned, "COMMIT_ROLLBACK", None)?;
            bail!("COMMIT_ROLLBACK");
        }
        match known_at(&self.db, pinned.seq)? {
            Some(p) if &p == pinned => Ok(()),
            Some(_) => {
                self.record_evidence(pinned, "SYNC_FORK", None)?;
                bail!("SYNC_FORK");
            }
            None if s.mode == "active" => {
                self.record_evidence(pinned, "UNEXPECTED_REMOTE_ADVANCE", None)?;
                bail!("UNEXPECTED_REMOTE_ADVANCE");
            }
            None => bail!("UNKNOWN_REMOTE_TIP"),
        }
    }

    pub fn evidence(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        ensure!((1..=MAX_BATCH).contains(&limit), "INVALID_SYNC_PAGE");
        let mut stmt = self.db.prepare("SELECT epoch,seq,hash,reason,commit_json FROM sync_evidence ORDER BY rowid DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit], |r| {
            Ok((
                read_position(r, 0)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.map(|row| {
            let (position, reason, raw) = row?;
            let event = raw
                .as_deref()
                .map(serde_json::from_str::<Commit>)
                .transpose()?;
            Ok(serde_json::json!({"position":position,"reason":reason,"event":event}))
        })
        .collect()
    }

    /// Advance visibility to an independently checked exported commit. This
    /// never creates a commit and does not trust an HTTP status or listing.
    pub fn confirm_export(&mut self, pinned: &Position) -> Result<()> {
        worker::require_unbound(&self.db)?;
        pinned.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        ensure!(
            s.mode == "active" || s.mode == "stopped",
            "SYNC_CONFIRM_BLOCKED"
        );
        // Handoff immediately changes the designated publisher in the log. The
        // old host may still acknowledge the last commit it itself exported.
        let authorized = if s.mode == "active" {
            s.local.matches(&s.active)
        } else {
            // A follower cannot export an old host's handoff out of its own journal.
            let origin: Option<i64> = tx.query_row(
                "SELECT retired_seq FROM publisher_state WHERE id=1",
                [],
                |r| r.get(0),
            )?;
            origin == Some(pinned.seq)
        };
        ensure!(authorized, "NOT_DESIGNATED_PUBLISHER");
        if s.mode == "active"
            && (pinned.seq < s.verified.seq || known_at(&tx, pinned.seq)?.as_ref() != Some(pinned))
        {
            drop(tx);
            // This operation accepts only independently checked claims.
            return self.check_remote_tip(pinned);
        }
        ensure!(pinned.seq >= s.verified.seq, "COMMIT_ROLLBACK");
        ensure!(
            known_at(&tx, pinned.seq)?.as_ref() == Some(pinned),
            "COMMIT_PIN_MISMATCH"
        );
        set_verified(&tx, pinned)?;
        tx.commit()?;
        Ok(())
    }

    /// Stop this writer and create its single immutable handoff. No new
    /// adjudication on this host is possible after this transaction commits.
    pub fn stop_for_handoff(&mut self, checked: &Position, next: Publisher) -> Result<Commit> {
        worker::require_unbound(&self.db)?;
        next.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        if s.mode == "stopped" {
            let retired: Option<String> = tx.query_row(
                "SELECT c.commit_json FROM publisher_state s JOIN sync_commits c ON c.seq=s.retired_seq WHERE s.id=1",
                [], |r| r.get(0)
            ).optional()?;
            if let Some(data) = retired {
                let commit: Commit = serde_json::from_str(&data)?;
                if &commit.parent == checked
                    && matches!(&commit.event, Event::Handoff { next: saved } if saved == &next)
                {
                    return Ok(commit);
                }
            }
        }
        ensure!(
            s.mode == "active" && s.local.matches(&s.active),
            "NOT_DESIGNATED_PUBLISHER"
        );
        ensure!(!s.local.matches(&next), "HANDOFF_SAME_HOST");
        ensure!(
            &s.verified == checked && s.verified == s.head,
            "UNEXPORTED_COMMITS"
        );
        let commit = Commit {
            format: LOG_FORMAT,
            space_id: s.space,
            publisher: s.active.clone(),
            seq: s.head.seq.checked_add(1).context("SEQUENCE_EXHAUSTED")?,
            parent: s.head.clone(),
            event: Event::Handoff { next },
        };
        insert_event(&tx, &s, &commit)?;
        tx.execute(
            "UPDATE publisher_state SET retired_seq=?1 WHERE id=1",
            [commit.seq],
        )?;
        tx.commit()?;
        Ok(commit)
    }

    /// An explicit local operator action after the old host has been stopped.
    /// No cloud listing, timeout, lock, or heartbeat can call this automatically.
    pub fn activate_handoff(&mut self, checked: &Position) -> Result<()> {
        worker::require_unbound(&self.db)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        ensure!(
            matches!(s.mode.as_str(), "follower" | "active") && s.local.matches(&s.active),
            "NOT_DESIGNATED_PUBLISHER"
        );
        ensure!(
            &s.head == checked && s.verified == s.head,
            "COMMIT_PIN_MISMATCH"
        );
        let data: String = tx
            .query_row(
                "SELECT commit_json FROM sync_commits WHERE epoch=?1 AND seq=?2",
                params![checked.epoch.to_string(), checked.seq],
                |r| r.get(0),
            )
            .context("MISSING_HANDOFF")?;
        let commit: Commit = serde_json::from_str(&data)?;
        ensure!(
            !matches!(commit.event, Event::WorkerHandoff { .. }),
            "WORKER_ACTIVATION_REQUIRED"
        );
        ensure!(
            matches!(commit.event, Event::Handoff { ref next } if next == &s.active)
                && commit.position()? == *checked,
            "MISSING_HANDOFF"
        );
        if s.mode == "active" {
            return Ok(());
        }
        ensure!(
            tx.execute("UPDATE publisher_state SET mode='active' WHERE id=1 AND mode='follower' AND epoch=?1 AND head_seq=?2",
                params![s.active.epoch.to_string(), checked.seq])? == 1, "PUBLISHER_HIGH_WATER_CHANGED"
        );
        tx.commit()?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
