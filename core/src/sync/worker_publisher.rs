use super::*;
use crate::sync::package::{Bundle, Key};
use crate::{publish, sync_format};
use std::io::Write;

const SCHEMA: &str = "
CREATE TABLE worker_publisher (
    id INTEGER PRIMARY KEY CHECK(id=1),
    scope TEXT NOT NULL,
    publisher_json TEXT NOT NULL,
    origin_json TEXT NOT NULL,
    key_binding TEXT NOT NULL,
    source_package TEXT
) STRICT;
CREATE TABLE worker_tasks (
    seq INTEGER PRIMARY KEY,
    op_id TEXT NOT NULL UNIQUE REFERENCES sync_operations(id)
) STRICT;
CREATE TABLE worker_exports (
    seq INTEGER PRIMARY KEY REFERENCES sync_commits(seq),
    package TEXT NOT NULL UNIQUE,
    body BLOB NOT NULL
) STRICT;
PRAGMA user_version=2;
";

#[derive(Debug, Serialize)]
pub struct Authorization {
    pub scope: String,
    pub publisher: Publisher,
    pub origin: Position,
    pub source_package: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Export {
    pub tip: Position,
    pub package: String,
}

fn auth(db: &Connection) -> Result<Authorization> {
    ensure!(bound(db)?, "WORKER_AUTHORIZATION_REQUIRED");
    let row = db.query_row(
        "SELECT scope,publisher_json,origin_json,source_package FROM worker_publisher WHERE id=1",
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get(3)?,
            ))
        },
    )?;
    Ok(Authorization {
        scope: row.0,
        publisher: serde_json::from_str(&row.1)?,
        origin: serde_json::from_str(&row.2)?,
        source_package: row.3,
    })
}

fn bind(
    tx: &Transaction<'_>,
    s: &State,
    scope: &str,
    checked: &Position,
    source_package: Option<&str>,
    key: &Key,
) -> Result<()> {
    require_unbound(tx)?;
    pin(scope)?;
    ensure!(
        s.head == *checked && s.head == s.verified,
        "UNEXPORTED_COMMITS"
    );
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO worker_publisher VALUES(1,?1,?2,?3,?4,?5)",
        params![
            scope,
            encoded(&s.active)?,
            encoded(checked)?,
            key.worker_local_binding(),
            source_package
        ],
    )?;
    Ok(())
}

fn export_data(db: &Connection, seq: i64) -> Result<Option<(String, Vec<u8>)>> {
    Ok(db
        .query_row(
            "SELECT package,body FROM worker_exports WHERE seq=?1",
            [seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn commit_at(db: &Connection, seq: i64) -> Result<Commit> {
    let raw: String = db.query_row(
        "SELECT commit_json FROM sync_commits WHERE seq=?1",
        [seq],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&raw)?)
}

fn retired(db: &Connection) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT retired_seq FROM publisher_state WHERE id=1",
        [],
        |r| r.get(0),
    )?)
}

fn queue(db: &Connection, limit: usize) -> Result<Vec<Request>> {
    let mut stmt = db.prepare(
        "SELECT o.request_json FROM worker_tasks w JOIN sync_operations o ON w.op_id=o.id
         WHERE o.seq IS NULL ORDER BY w.seq LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit], |r| r.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

fn add_task(tx: &Transaction<'_>, op: Uuid) -> Result<()> {
    tx.execute(
        "INSERT INTO worker_tasks(op_id) VALUES(?1)",
        [op.to_string()],
    )?;
    Ok(())
}

fn freeze(tx: &Transaction<'_>, commit: &Commit, key: &Key) -> Result<Export> {
    let tip = commit.position()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("package");
    let package = Bundle::Commits {
        after: commit.parent.clone(),
        commits: vec![commit.clone()],
    }
    .seal(key, &path)?;
    let body = std::fs::read(path)?;
    ensure!(digest(&body) == package, "WORKER_EXPORT_CHANGED");
    tx.execute(
        "INSERT INTO worker_exports VALUES(?1,?2,?3)",
        params![tip.seq, package, body],
    )?;
    Ok(Export { tip, package })
}

fn verify_export(db: &Connection, key: &Key, seq: i64, path: &Path) -> Result<Export> {
    let (package, body) = export_data(db, seq)?.context("WORKER_EXPORT_MISSING")?;
    sync_format::object_key(&package)?;
    ensure!(digest(&body) == package, "WORKER_EXPORT_CHANGED");
    publish(path, |out| Ok(out.write_all(&body)?))?;
    let Bundle::Commits { after, commits } = Bundle::open_pinned(key, path, &package)? else {
        bail!("WRONG_SYNC_BUNDLE_KIND");
    };
    let commit = commit_at(db, seq)?;
    ensure!(
        commits.as_slice() == std::slice::from_ref(&commit) && after == commit.parent,
        "WORKER_EXPORT_CHANGED"
    );
    Ok(Export {
        tip: commit.position()?,
        package,
    })
}

impl Journal {
    pub fn worker_authorization(&self) -> Result<Option<Authorization>> {
        if bound(&self.db)? {
            Ok(Some(auth(&self.db)?))
        } else {
            Ok(None)
        }
    }

    /// Explicitly adopt the already active writer for the same test space.
    pub fn worker_adopt(&mut self, scope: &str, checked: &Position, key: &Key) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        ensure!(
            s.mode == "active" && s.local.matches(&s.active),
            "NOT_DESIGNATED_PUBLISHER"
        );
        if bound(&tx)? {
            let a = Self::authorized(&tx, &s, scope, key)?;
            ensure!(
                a.scope == scope && a.origin == *checked && a.source_package.is_none(),
                "WORKER_BINDING_CHANGED"
            );
            return Ok(());
        }
        bind(&tx, &s, scope, checked, None, key)?;
        ensure!(
            tx.execute(
                "INSERT INTO worker_tasks(op_id) SELECT id FROM sync_operations
                         WHERE seq IS NULL ORDER BY rowid LIMIT ?1",
                [MAX_QUEUE + 1]
            )? <= MAX_QUEUE,
            "WORKER_QUEUE_LIMIT"
        );
        tx.commit()?;
        Ok(())
    }

    /// The caller must receive both tuple pins through an independent trusted
    /// channel with explicit confirmation that the old process retired.
    /// The file must come from an exact destination readback.
    pub fn worker_activate(
        &mut self,
        scope: &str,
        checked: &Position,
        package: &str,
        key: &Key,
        readback: &Path,
        old_publisher: &Publisher,
    ) -> Result<()> {
        pin(scope)?;
        let Bundle::Commits { commits, .. } = Bundle::open_pinned(key, readback, package)? else {
            bail!("WRONG_SYNC_BUNDLE_KIND");
        };
        let [commit] = commits.as_slice() else {
            bail!("INVALID_WORKER_HANDOFF");
        };
        let Event::WorkerHandoff {
            next,
            scope: expected,
            queue,
        } = &commit.event
        else {
            bail!("INVALID_WORKER_HANDOFF");
        };
        ensure!(expected == scope, "WORKER_BINDING_CHANGED");
        ensure!(&commit.position()? == checked, "COMMIT_PIN_MISMATCH");
        ensure!(
            &commit.publisher == old_publisher,
            "WORKER_INVALID_CONFIRMATION"
        );
        let s = state(&self.db)?;
        ensure!(
            s.space == commit.space_id && s.local.matches(next),
            "NOT_DESIGNATED_PUBLISHER"
        );
        if bound(&self.db)? {
            let a = Self::authorized(&self.db, &s, scope, key)?;
            ensure!(
                s.mode == "active"
                    && a.scope == scope
                    && a.publisher == *next
                    && a.origin == *checked
                    && a.source_package.as_deref() == Some(package),
                "WORKER_ACTIVATION_CHANGED"
            );
            return Ok(());
        }
        // Replay may already have occurred. The imported event alone cannot
        // transition to active. Crash between replay and bind leaves follower.
        self.apply_pinned(&commits, checked)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        ensure!(
            s.mode == "follower" && s.active == *next,
            "NOT_DESIGNATED_PUBLISHER"
        );
        bind(&tx, &s, scope, checked, Some(package), key)?;
        for request in queue {
            add_task(&tx, request.op_id)?;
        }
        ensure!(
            tx.execute(
                "UPDATE publisher_state SET mode='active' WHERE id=1 AND mode='follower'",
                []
            )? == 1,
            "WORKER_ACTIVATION_CHANGED"
        );
        tx.commit()?;
        Ok(())
    }

    fn authorized(db: &Connection, s: &State, scope: &str, key: &Key) -> Result<Authorization> {
        let a = auth(db)?;
        ensure!(a.scope == scope, "WORKER_BINDING_CHANGED");
        let existing: String = db.query_row(
            "SELECT key_binding FROM worker_publisher WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        ensure!(existing == key.worker_local_binding(), "WORKER_KEY_CHANGED");
        ensure!(
            s.local.matches(&a.publisher) && matches!(s.mode.as_str(), "active" | "stopped"),
            "WORKER_PUBLISHER_BLOCKED"
        );
        Ok(a)
    }

    pub fn worker_enqueue(
        &mut self,
        scope: &str,
        key: &Key,
        path: &Path,
        package: &str,
    ) -> Result<Receipt> {
        let Bundle::Request { request } = Bundle::open_pinned(key, path, package)? else {
            bail!("WRONG_SYNC_BUNDLE_KIND");
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        let a = Self::authorized(&tx, &s, scope, key)?;
        request.validate_envelope(s.space)?;
        let hash = request.fingerprint()?;
        if let Some(stored) = op_digest(&tx, request.op_id)? {
            ensure!(stored == hash, "OP_ID_DIGEST_CONFLICT");
        }
        let inherited_or_done = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_operations o LEFT JOIN worker_tasks w ON w.op_id=o.id
                           WHERE o.id=?1 AND (w.seq IS NOT NULL OR o.seq IS NOT NULL))",
            [request.op_id.to_string()],
            |r| r.get::<_, bool>(0),
        )?;
        if !inherited_or_done {
            ensure!(
                s.mode == "active" && s.active == a.publisher,
                "NOT_DESIGNATED_PUBLISHER"
            );
            let queued: usize =
                tx.query_row("SELECT count(*) FROM worker_tasks", [], |r| r.get(0))?;
            ensure!(queued < MAX_QUEUE, "WORKER_QUEUE_LIMIT");
            accept(&tx, &request, &hash, "received_by_publisher")?;
            add_task(&tx, request.op_id)?;
        }
        tx.commit()?;
        self.receipt(request.op_id)?.context("MISSING_RECEIPT")
    }

    pub fn worker_stop(
        &mut self,
        scope: &str,
        checked: &Position,
        next: Publisher,
        key: &Key,
    ) -> Result<Export> {
        next.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        let a = Self::authorized(&tx, &s, scope, key)?;
        if s.mode == "stopped" {
            let seq = retired(&tx)?.context("NOT_DESIGNATED_PUBLISHER")?;
            let commit = commit_at(&tx, seq)?;
            ensure!(
                commit.parent == *checked
                    && matches!(&commit.event, Event::WorkerHandoff {next: saved, ..} if saved == &next),
                "WORKER_HANDOFF_CHANGED"
            );
            let (package, _) = export_data(&tx, seq)?.context("WORKER_EXPORT_MISSING")?;
            return Ok(Export {
                tip: commit.position()?,
                package,
            });
        }
        ensure!(
            s.mode == "active" && s.active == a.publisher,
            "NOT_DESIGNATED_PUBLISHER"
        );
        ensure!(!s.local.matches(&next), "HANDOFF_SAME_HOST");
        ensure!(
            s.verified == *checked && s.head == s.verified,
            "UNEXPORTED_COMMITS"
        );
        let queued = queue(&tx, MAX_QUEUE + 1)?;
        ensure!(queued.len() <= MAX_QUEUE, "WORKER_QUEUE_LIMIT");
        let commit = Commit {
            format: LOG_FORMAT,
            space_id: s.space,
            publisher: s.active.clone(),
            seq: s.head.seq.checked_add(1).context("SEQUENCE_EXHAUSTED")?,
            parent: s.head.clone(),
            event: Event::WorkerHandoff {
                next,
                scope: scope.into(),
                queue: queued,
            },
        };
        insert_event(&tx, &s, &commit)?;
        let result = freeze(&tx, &commit, key)?;
        tx.execute(
            "UPDATE publisher_state SET retired_seq=?1 WHERE id=1",
            [commit.seq],
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Prepare exactly one frozen export. Unconfirmed exports always take
    /// priority over allocating another sequence number. A retired worker
    /// can recheck publication of its own final handoff.
    pub fn worker_prepare(
        &mut self,
        scope: &str,
        key: &Key,
        output: &Path,
    ) -> Result<Option<Export>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        let a = Self::authorized(&tx, &s, scope, key)?;
        let seq = match s.mode.as_str() {
            "stopped" => retired(&tx)?.context("NOT_DESIGNATED_PUBLISHER")?,
            "active" if s.active == a.publisher => {
                if s.head != s.verified {
                    ensure!(
                        s.verified.seq.checked_add(1) == Some(s.head.seq),
                        "WORKER_EXPORT_MISSING"
                    );
                    s.head.seq
                } else if let Some(request) = queue(&tx, 1)?.pop() {
                    let op = request.op_id;
                    let commit = Self::adjudicate_in(&tx, request)?;
                    freeze(&tx, &commit, key)?;
                    // Keep the queue bounded. The immutable operation, terminal
                    // decision and frozen ciphertext remain durable together.
                    ensure!(
                        tx.execute("DELETE FROM worker_tasks WHERE op_id=?1", [op.to_string()])?
                            == 1,
                        "WORKER_TASK_CHANGED"
                    );
                    commit.seq
                } else {
                    return Ok(None);
                }
            }
            _ => bail!("NOT_DESIGNATED_PUBLISHER"),
        };
        tx.commit()?;
        Ok(Some(verify_export(&self.db, key, seq, output)?))
    }

    pub fn worker_export(
        &self,
        scope: &str,
        key: &Key,
        tip: &Position,
        output: &Path,
    ) -> Result<Export> {
        let s = state(&self.db)?;
        Self::authorized(&self.db, &s, scope, key)?;
        ensure!(
            tip.seq <= s.verified.seq && known_at(&self.db, tip.seq)?.as_ref() == Some(tip),
            "UNVERIFIED_REPLAY_TIP"
        );
        verify_export(&self.db, key, tip.seq, output)
    }

    /// Record independent ciphertext readback from the configured target.
    /// Merely preparing, uploading or listing an object does not do so.
    pub fn worker_confirm(
        &mut self,
        scope: &str,
        key: &Key,
        export: &Export,
        verified_package: &str,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let s = state(&tx)?;
        let a = Self::authorized(&tx, &s, scope, key)?;
        let allowed = (s.mode == "active" && s.active == a.publisher)
            || (s.mode == "stopped" && retired(&tx)? == Some(export.tip.seq));
        ensure!(allowed, "NOT_DESIGNATED_PUBLISHER");
        let (package, _) = export_data(&tx, export.tip.seq)?.context("WORKER_EXPORT_MISSING")?;
        ensure!(
            package == export.package
                && package == verified_package
                && s.head == export.tip
                && (s.verified == s.head || s.verified.seq.checked_add(1) == Some(s.head.seq)),
            "WORKER_EXPORT_CHANGED"
        );
        set_verified(&tx, &export.tip)?;
        tx.commit()?;
        Ok(())
    }
}
