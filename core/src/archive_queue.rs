//! Opt-in append-only hard-link archiving. The catalog lock serializes all tasks.
use super::*;
use crate::archive::{disambiguate, safe_name};
use crate::link_scope::{self, boundary_stamp};
use anyhow::{Context, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use unicode_normalization::UnicodeNormalization;

fn same_link_entry(metadata: &fs::Metadata, path: &Path, stamp: &Stamp) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        Stamp::from(metadata).is_ok_and(|current| current == *stamp)
    }
    #[cfg(windows)]
    {
        metadata.is_file() && Stamp::at(path).is_ok_and(|current| current == *stamp)
    }
}

#[derive(Clone, Debug)]
struct Rule {
    id: String,
    source: String,
    target: PathBuf,
    by: String,
    source_scope: String,
    target_scope: String,
    enabled: bool,
    tip: i64,
    cursor: i64,
    seen_count: i64,
    fault: Option<String>,
    fault_task: Option<i64>,
}
#[derive(Debug)]
struct Task {
    pos: i64,
    asset: String,
    label: String,
    bucket: String,
    state: String,
    src: Option<PathBuf>,
    dest: Option<PathBuf>,
    identity: Option<String>,
}
struct Observation {
    asset: String,
    label: String,
    protected: bool,
}
fn normalized(label: &str) -> String {
    label
        .nfc()
        .collect::<String>()
        .trim()
        .to_lowercase()
        .nfc()
        .collect()
}
fn bucket_name(by: &str, label: &str) -> String {
    let mut name = safe_name(label);
    if by == "place" {
        // Canonically equivalent labels share a key. The suffix distinguishes labels
        // whose display names collide after sanitizing or folding on the target volume.
        let hash = digest(label.as_bytes());
        while name.len() > 173 {
            name.pop();
        }
        format!("{}~{}", name, &hash[..16])
    } else {
        name
    }
}
impl Catalog {
    pub(crate) fn validate_auto_request(&self, request: &Value) -> Result<Value> {
        let input = Path::new(request["target"].as_str().context("INVALID_DESTINATION")?);
        let target = input.canonicalize()?;
        let source = request["source"].as_str().context("UNKNOWN_ROOT")?;
        let field = request["by"].as_str().context("INVALID_RULE")?;
        ensure!(matches!(field, "kind" | "year" | "place"), "INVALID_RULE");
        self.guard_output(&target)?;
        self.guard_root(&target)?;
        let root = self.online_work_source(source)?;
        let (from, to) = link_scope::check_roots(&root.path, &root.identity, &target)?;
        ensure!(fs::read_dir(&target)?.next().is_none(), "NOT_EMPTY");
        Ok(json!({
            "op":"archive-enable","target":target,"source":source,"by":field,
            "identity":link_scope::file_identity(&to)?,"source_scope":boundary_stamp(&from)?,
            "target_scope":boundary_stamp(&to)?
        }))
    }

    fn online_work_source(&self, source: &str) -> Result<Source> {
        self.sources()?
            .into_iter()
            .find(|r| r.id == source && r.status == "online" && r.role == "work")
            .context("SOURCE_OFFLINE")
    }

    pub(crate) fn enable_auto_archive(&self, request: &Value) -> Result<Value> {
        let checked = self.validate_auto_request(request)?;
        ensure!(request == &checked, "ROOT_CHANGED");
        let rule_id = id();
        self.db.execute(
            "INSERT INTO projections VALUES(?,?)",
            params![checked["target"].as_str(), checked["identity"].as_str()],
        )?;
        self.db.execute(
            "INSERT INTO auto_rules(id,source,target,by_field,source_scope,target_scope,enabled)
             VALUES(?,?,?,?,?,?,1)",
            params![
                rule_id,
                checked["source"].as_str(),
                checked["target"].as_str(),
                checked["by"].as_str(),
                checked["source_scope"].as_str(),
                checked["target_scope"].as_str()
            ],
        )?;
        let rule = self.archive_rule(&rule_id)?;
        let count = self.record_baseline(&rule)?;
        Ok(json!({"archive_rule":rule.id,"archive_state":"enabled","baseline":count,"count":0}))
    }

    fn archive_rule(&self, id: &str) -> Result<Rule> {
        self.archive_rules()?
            .into_iter()
            .find(|r| r.id == id)
            .context("UNKNOWN_ARCHIVE_RULE")
    }

    fn archive_rules(&self) -> Result<Vec<Rule>> {
        let mut query = self.db.prepare(
            "SELECT id,source,target,by_field,source_scope,target_scope,enabled,tip,cursor,seen_count,fault,fault_task FROM auto_rules ORDER BY id",
        )?;
        Ok(query
            .query_map([], |r| {
                Ok(Rule {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    target: PathBuf::from(r.get::<_, String>(2)?),
                    by: r.get(3)?,
                    source_scope: r.get(4)?,
                    target_scope: r.get(5)?,
                    enabled: r.get(6)?,
                    tip: r.get(7)?,
                    cursor: r.get(8)?,
                    seen_count: r.get(9)?,
                    fault: r.get(10)?,
                    fault_task: r.get(11)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn visit_archive_candidates(
        &self,
        rule: &Rule,
        asset: Option<&str>,
        mut visit: impl FnMut(Observation) -> Result<()>,
    ) -> Result<()> {
        let field = match rule.by.as_str() {
            "kind" => "f.kind",
            "year" => "substr(v.day,1,4)",
            "place" => "f.place",
            _ => bail!("INVALID_RULE"),
        };
        let scope = if asset.is_some() { "AND asset=?2" } else { "" };
        // The caller already confirmed the root is an online work source. Group its
        // entries before joining so hard links cost one observation per asset.
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT v.asset,{field} label,v.protected
            FROM (SELECT DISTINCT asset FROM entries WHERE root=?1 AND missing=0 {scope}) e
            JOIN visible v ON v.asset=e.asset JOIN files f ON f.id=e.asset
            WHERE length({field})>0 ORDER BY v.asset"
        ))?;
        let binds = [rule.source.as_str(), asset.unwrap_or_default()];
        for item in stmt.query_map(
            rusqlite::params_from_iter(&binds[..if asset.is_some() { 2 } else { 1 }]),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )? {
            let (asset, raw, protected) = item?;
            let label = normalized(&raw);
            if label.is_empty() {
                continue;
            }
            visit(Observation {
                asset,
                label,
                protected,
            })?;
        }
        Ok(())
    }

    // Baselines include previously handled, deliberately ignored, and queued labels.
    // A published receipt is distinct and only exists after a filesystem identity check.
    fn record_baseline(&self, rule: &Rule) -> Result<i64> {
        let mut added = 0;
        let mut put = self
            .db
            .prepare_cached("INSERT INTO auto_seen VALUES(?,?,?) ON CONFLICT DO NOTHING")?;
        self.visit_archive_candidates(rule, None, |obs| {
            added += put.execute(params![rule.id, obs.asset, obs.label])? as i64;
            Ok(())
        })?;
        self.db.execute(
            "UPDATE auto_rules SET seen_count=seen_count+? WHERE id=?",
            params![added, rule.id],
        )?;
        Ok(added)
    }

    pub(crate) fn baseline_archive_observations(&self) -> Result<()> {
        for rule in self.archive_rules()? {
            if self.online_work_source(&rule.source).is_ok() {
                if let Err(e) = self.check_archive_checkpoint(&rule) {
                    self.record_archive_fault(&rule.id, &e.to_string(), None)?;
                } else {
                    self.record_baseline(&rule)?;
                }
            }
        }
        Ok(())
    }

    /// Called in the same transaction as facts. Every complete observation is sealed
    /// with its expected task count, even when its result is empty.
    pub(crate) fn queue_archive_observations(
        &self,
        scanned: bool,
        asset: Option<&str>,
    ) -> Result<()> {
        for rule in self.archive_rules()? {
            if self.online_work_source(&rule.source).is_err() || (!scanned && rule.by == "kind") {
                continue;
            }
            // Keep read-only scanning usable if the archive checkpoint is damaged.
            if let Err(e) = self.check_archive_checkpoint(&rule) {
                self.record_archive_fault(&rule.id, &e.to_string(), None)?;
                continue;
            }
            if !rule.enabled {
                if scanned {
                    self.record_baseline(&rule)?;
                }
                continue;
            }
            let seq = rule
                .tip
                .checked_add(1)
                .context("ARCHIVE_SEQUENCE_OVERFLOW")?;
            self.db.execute(
                "INSERT INTO auto_events(rule,seq,expected) VALUES(?,?,0)",
                params![rule.id, seq],
            )?;
            let (mut count, mut added) = (0, 0);
            let mut put_seen = self
                .db
                .prepare_cached("INSERT INTO auto_seen VALUES(?,?,?) ON CONFLICT DO NOTHING")?;
            let mut put_task=self.db.prepare_cached(
                "INSERT INTO auto_tasks(rule,seq,pos,asset,label,bucket,state) VALUES(?,?,?,?,?,?,'queued')")?;
            self.visit_archive_candidates(&rule, asset, |obs| {
                if put_seen.execute(params![rule.id, obs.asset, obs.label])? == 1 {
                    added += 1;
                    if !obs.protected {
                        put_task.execute(params![
                            rule.id,
                            seq,
                            count,
                            obs.asset,
                            obs.label,
                            bucket_name(&rule.by, &obs.label)
                        ])?;
                        count += 1;
                    }
                }
                Ok(())
            })?;
            self.db.execute(
                "UPDATE auto_events SET expected=? WHERE rule=? AND seq=?",
                params![count, rule.id, seq],
            )?;
            ensure!(
                self.db.execute(
                    "UPDATE auto_rules SET tip=?,seen_count=seen_count+? WHERE id=? AND tip=?",
                    params![seq, added, rule.id, rule.tip]
                )? == 1,
                "ARCHIVE_QUEUE_CHANGED"
            );
        }
        Ok(())
    }

    fn record_archive_fault(&self, id: &str, fault: &str, task: Option<i64>) -> Result<()> {
        self.db.execute(
            "UPDATE auto_rules SET fault=?,fault_task=? WHERE id=?",
            params![fault, task, id],
        )?;
        Ok(())
    }

    fn check_archive_checkpoint(&self, rule: &Rule) -> Result<()> {
        let count: i64 = self.db.query_row(
            "SELECT count(*) FROM auto_seen WHERE rule=?",
            [&rule.id],
            |r| r.get(0),
        )?;
        ensure!(count == rule.seen_count, "ARCHIVE_BASELINE_MISSING");
        let (n,complete,latest):(i64,i64,i64)=self.db.query_row(
            "SELECT count(*),coalesce(sum(done),0),coalesce(max(seq),0) FROM auto_events WHERE rule=? AND seq<=?",
            params![rule.id,rule.cursor],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        ensure!(
            n == rule.cursor && complete == rule.cursor && latest == rule.cursor,
            "ARCHIVE_CHECKPOINT_INVALID"
        );
        let broken: bool = self.db.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM auto_events e WHERE e.rule=?1 AND e.seq<=?2 AND
               e.expected<>(SELECT count(*) FROM auto_tasks t WHERE t.rule=e.rule AND t.seq=e.seq)
             ) OR EXISTS(
               SELECT 1 FROM auto_tasks t
               LEFT JOIN auto_seen s ON t.rule=s.rule AND t.asset=s.asset AND t.label=s.label
               LEFT JOIN published p ON p.root=?3 AND p.rule=t.rule AND p.asset=t.asset AND p.bucket=t.bucket
               WHERE t.rule=?1 AND (s.label IS NULL OR
                (t.seq<=?2 AND t.state NOT IN ('done','skipped')) OR
                (t.state='done' AND (p.path IS NULL OR p.path<>t.dest OR p.identity<>t.identity)))
             )",
            params![rule.id,rule.cursor,text(&rule.target)?],|r|r.get(0))?;
        ensure!(!broken, "ARCHIVE_CHECKPOINT_INVALID");
        Ok(())
    }

    pub fn archive_status(&self) -> Result<Value> {
        Ok(json!(
            self.archive_rules()?
                .into_iter()
                .map(|r| json!({"rule":r.id,"source":r.source,"target":r.target,
            "by":r.by,"enabled":r.enabled,"cursor":r.cursor,"tip":r.tip,
            "state":if !r.enabled {"paused"} else if r.fault.is_some() {"needs_review"} else if r.tip>r.cursor {"queued"} else {"ready"},
            "error":r.fault,"task":r.fault_task,"seq":r.cursor.saturating_add(1)}))
                .collect::<Vec<_>>()
        ))
    }

    pub fn pause_archive(&self, id: &str) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        ensure!(
            self.db
                .execute("UPDATE auto_rules SET enabled=0 WHERE id=?", [id])?
                == 1,
            "UNKNOWN_ARCHIVE_RULE"
        );
        self.bump()?;
        tx.commit()?;
        Ok(json!({"rule":id,"state":"paused"}))
    }

    pub fn resume_archive(&self, id: &str) -> Result<Value> {
        let rule = self.archive_rule(id)?;
        ensure!(!rule.enabled, "ARCHIVE_ALREADY_ENABLED");
        self.check_archive_checkpoint(&rule)?;
        self.check_archive_target(&rule)?;
        self.scan(|_| Ok(()))?;
        let rule = self.archive_rule(id)?;
        self.check_archive_checkpoint(&rule)?;
        self.check_archive_target(&rule)?;
        let tx = self.db.unchecked_transaction()?;
        let ignored = self.record_baseline(&rule)?;
        self.db
            .execute("UPDATE auto_rules SET enabled=1 WHERE id=?", [id])?;
        self.bump()?;
        tx.commit()?;
        Ok(json!({"rule":id,"state":"enabled","additional_baseline":ignored}))
    }

    /// Acknowledge a single unresolved task without creating any directory entry.
    /// Its label stays in the append-only baseline.
    pub fn skip_archive_task(&self, id: &str, seq: i64, pos: i64) -> Result<Value> {
        let rule = self.archive_rule(id)?;
        self.check_archive_checkpoint(&rule)?;
        ensure!(
            rule.fault_task == Some(pos) && rule.cursor.checked_add(1) == Some(seq),
            "ARCHIVE_TASK_CHANGED"
        );
        let tx = self.db.unchecked_transaction()?;
        ensure!(self.db.execute("UPDATE auto_tasks SET state='skipped' WHERE rule=? AND seq=? AND pos=?
            AND seq=(SELECT cursor+1 FROM auto_rules WHERE id=?1) AND state IN ('queued','armed')
            AND NOT EXISTS(SELECT 1 FROM auto_tasks older WHERE older.rule=?1 AND older.seq=?2 AND older.pos<?3
                AND older.state NOT IN ('done','skipped'))",
            params![id,seq,pos])? == 1, "ARCHIVE_TASK_CHANGED");
        self.db.execute(
            "UPDATE auto_rules SET fault=NULL,fault_task=NULL WHERE id=?",
            [id],
        )?;
        tx.commit()?;
        Ok(json!({"rule":id,"seq":seq,"task":pos,"state":"skipped"}))
    }

    pub fn run_archive(&self) -> Result<Vec<Value>> {
        let mut output = vec![];
        for rule in self.archive_rules()?.into_iter().filter(|r| r.enabled) {
            let (mut cursor, mut entries) = (rule.cursor, 0);
            let mut task = None;
            let result = (|| -> Result<()> {
                self.check_archive_checkpoint(&rule)?;
                let (source, target) = self.check_archive_target(&rule)?;
                while cursor < rule.tip {
                    let seq = cursor + 1;
                    let (expected, done): (u64, bool) = self
                        .db
                        .query_row(
                            "SELECT expected,done FROM auto_events WHERE rule=? AND seq=?",
                            params![rule.id, seq],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .context("ARCHIVE_EVENT_GAP")?;
                    ensure!(!done, "ARCHIVE_CHECKPOINT_INVALID");
                    let mut stmt = self.db.prepare(
                        "SELECT pos,asset,label,bucket,state,src,dest,identity
                        FROM auto_tasks WHERE rule=? AND seq=? ORDER BY pos",
                    )?;
                    let tasks: Vec<Task> = stmt
                        .query_map(params![rule.id, seq], |r| {
                            Ok(Task {
                                pos: r.get(0)?,
                                asset: r.get(1)?,
                                label: r.get(2)?,
                                bucket: r.get(3)?,
                                state: r.get(4)?,
                                src: r.get::<_, Option<String>>(5)?.map(PathBuf::from),
                                dest: r.get::<_, Option<String>>(6)?.map(PathBuf::from),
                                identity: r.get(7)?,
                            })
                        })?
                        .collect::<rusqlite::Result<_>>()?;
                    ensure!(
                        tasks.len() as u64 == expected
                            && tasks.iter().enumerate().all(|(i, t)| t.pos == i as i64),
                        "ARCHIVE_EVENT_GAP"
                    );
                    for mut t in tasks {
                        task = Some(t.pos);
                        entries += u64::from(
                            self.apply_archive_task(&rule, &source, &target, seq, &mut t)?,
                        );
                    }
                    task = None;
                    let tx = self.db.unchecked_transaction()?;
                    ensure!(
                        self.db.execute(
                            "UPDATE auto_rules SET cursor=? WHERE id=? AND cursor=?",
                            params![seq, rule.id, cursor]
                        )? == 1,
                        "ARCHIVE_CHECKPOINT_INVALID"
                    );
                    self.db.execute(
                        "UPDATE auto_events SET done=1 WHERE rule=? AND seq=?",
                        params![rule.id, seq],
                    )?;
                    tx.commit()?;
                    cursor = seq;
                }
                Ok(())
            })();
            let report = match result {
                Ok(()) => {
                    if rule.fault.is_some() {
                        self.db.execute(
                            "UPDATE auto_rules SET fault=NULL,fault_task=NULL WHERE id=?",
                            [&rule.id],
                        )?;
                    }
                    json!({"rule":rule.id,"state":"done","cursor":cursor,"created":entries})
                }
                Err(e) => {
                    self.record_archive_fault(&rule.id, &e.to_string(), task)?;
                    json!({"rule":rule.id,"state":"needs_review","cursor":cursor,
                        "seq":cursor.saturating_add(1),"task":task,"created":entries,"error":e.to_string()})
                }
            };
            output.push(report);
        }
        Ok(output)
    }

    fn check_archive_target(&self, rule: &Rule) -> Result<(Source, File)> {
        self.guard_output(&rule.target)?;
        let source = self.online_work_source(&rule.source)?;
        let (from, target) = link_scope::check_roots(&source.path, &source.identity, &rule.target)?;
        ensure!(
            boundary_stamp(&from)? == rule.source_scope
                && boundary_stamp(&target)? == rule.target_scope,
            "SHARING_BOUNDARY_CHANGED"
        );
        let identity_expected: String = self.db.query_row(
            "SELECT identity FROM projections WHERE root=?",
            [text(&rule.target)?],
            |r| r.get(0),
        )?;
        ensure!(
            link_scope::file_identity(&target)? == identity_expected,
            "ROOT_CHANGED"
        );
        let mut stmt = self.db.prepare("SELECT label FROM buckets WHERE root=?")?;
        let mut known = BTreeSet::new();
        for row in stmt.query_map([text(&rule.target)?], |r| r.get::<_, String>(0))? {
            let label = row?;
            let path = safe_child(&rule.target, Path::new(&label))?;
            self.check_bucket(&rule.target, &label, &path)?;
            known.insert(label);
        }
        for item in fs::read_dir(&rule.target)? {
            let item = item?;
            ensure!(
                item.file_name().to_str().is_some_and(|n| known.contains(n)),
                "UNKNOWN_BUCKET"
            );
        }
        Ok((source, target))
    }

    fn apply_archive_task(
        &self,
        rule: &Rule,
        source: &Source,
        target: &File,
        seq: i64,
        task: &mut Task,
    ) -> Result<bool> {
        if matches!(task.state.as_str(), "done" | "skipped") {
            return Ok(false);
        }
        ensure!(
            self.db
                .query_row(
                    "SELECT 1 FROM auto_seen WHERE rule=? AND asset=? AND label=?",
                    params![rule.id, task.asset, task.label],
                    |_| Ok(())
                )
                .optional()?
                .is_some(),
            "ARCHIVE_BASELINE_MISSING"
        );
        ensure!(
            Path::new(&task.bucket).components().count() == 1
                && task.bucket == bucket_name(&rule.by, &task.label),
            "INVALID_BUCKET"
        );
        let dir = safe_child(&rule.target, Path::new(&task.bucket))?;
        self.check_bucket(&rule.target, &task.bucket, &dir)?;
        let (created, src, dest, key, previous) = if task.state == "queued" {
            let src: String = self.db.query_row("SELECT min(l.path) FROM live l JOIN visible v ON l.asset=v.asset
                 WHERE l.asset=? AND l.root=? AND l.status='online' AND l.role='work' AND v.protected=0 GROUP BY l.asset",
                 params![task.asset,rule.source], |r|r.get(0)).context("SOURCE_UNAVAILABLE_OR_PROTECTED")?;
            let src = PathBuf::from(src);
            let stamp = self.db.query_row(
                "SELECT identity,size,stamp,links,modified FROM files WHERE id=?",
                [&task.asset],
                |r| row_stamp(r, 0),
            )?;
            let f = stamp.open(&src)?;
            ensure!(src.starts_with(&source.path), "SOURCE_ROOT_CHANGED");
            let from_root = link_scope::open_dir(&source.path)?;
            ensure!(
                link_scope::file_identity(&from_root)? == source.identity,
                "SOURCE_ROOT_CHANGED"
            );
            ensure!(
                boundary_stamp(&from_root)? == rule.source_scope
                    && boundary_stamp(target)? == rule.target_scope,
                "SHARING_BOUNDARY_CHANGED"
            );
            // Validate before touching the target. The group reuses its root's policy.
            link_scope::check_link(&f, &src, &rule.target, &stamp)?;
            if !dir.try_exists()? {
                link_scope::create_child(target, &rule.target, &link_scope::component(&dir)?)?;
                self.db.execute(
                    "INSERT INTO buckets VALUES(?,?,?)",
                    params![
                        text(&rule.target)?,
                        task.bucket,
                        platform::identity_at(&dir)?
                    ],
                )?;
            }
            let name = safe_name(
                src.file_name()
                    .and_then(|n| n.to_str())
                    .context("INVALID_PATH")?,
            );
            let mut dest = dir.join(&name);
            let mut confirmed = false;
            for len in [8, 16, 36, 0] {
                match fs::symlink_metadata(&dest) {
                    Ok(m) if same_link_entry(&m, &dest, &stamp) => {
                        confirmed = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e.into()),
                    _ if len == 0 => bail!("NAME_CONFLICT"),
                    _ => {
                        dest = dir.join(disambiguate(
                            &name,
                            task.asset.get(..len).context("INVALID_ASSET")?,
                        ))
                    }
                }
            }
            ensure!(
                self.db.execute(
                    "UPDATE auto_tasks SET state='armed',src=?,dest=?,identity=?
                     WHERE rule=? AND seq=? AND pos=? AND state='queued'",
                    params![text(&src)?, text(&dest)?, stamp.key, rule.id, seq, task.pos]
                )? == 1,
                "ARCHIVE_TASK_CHANGED"
            );
            let (from, to) = link_scope::check_link(&f, &src, &dir, &stamp)?;
            self.check_bucket(&rule.target, &task.bucket, &dir)?;
            if !confirmed {
                link_scope::hard_link(&from, &src, &to, &dest)?;
            }
            (!confirmed, src, dest, stamp.key.clone(), Some(stamp))
        } else {
            ensure!(task.state == "armed", "ARCHIVE_TASK_CHANGED");
            (
                false,
                task.src.take().context("INVALID_PLAN")?,
                task.dest.take().context("INVALID_PLAN")?,
                task.identity.take().context("INVALID_PLAN")?,
                None,
            )
        };
        ensure!(
            dest.parent() == Some(dir.as_path())
                && dest.canonicalize().ok().as_ref() == Some(&dest),
            "ENTRY_NOT_CONFIRMED"
        );
        let current = Stamp::at(&dest).context("ENTRY_NOT_CONFIRMED")?;
        ensure!(src.starts_with(&source.path), "SOURCE_ROOT_CHANGED");
        let f = current.open(&src).context("ENTRY_NOT_CONFIRMED")?;
        link_scope::check_link(&f, &src, &dir, &current)?;
        ensure!(current.key == key, "ENTRY_NOT_CONFIRMED");
        let tx = self.db.unchecked_transaction()?;
        self.db.execute(
            "INSERT INTO published VALUES(?,?,?,?,?,?)",
            params![
                text(&rule.target)?,
                rule.id,
                task.asset,
                task.bucket,
                text(&dest)?,
                current.key
            ],
        )?;
        if previous.as_ref().is_some_and(|s| {
            s.size == current.size
                && s.changed.rsplitn(3, ':').nth(2) == current.changed.rsplitn(3, ':').nth(2)
                && (if created {
                    s.links.checked_add(1) == Some(current.links)
                } else {
                    *s == current
                })
        }) {
            self.db.execute(
                "UPDATE files SET links=?,stamp=?,hash=NULL,verified=NULL WHERE id=? AND identity=?",
                params![current.links,current.changed,task.asset,current.key],
            )?;
        } else {
            self.db.execute(
                "UPDATE files SET hash=NULL,verified=NULL WHERE id=? AND identity=?",
                params![task.asset, current.key],
            )?;
        }
        self.db.execute(
            "UPDATE auto_tasks SET state='done' WHERE rule=? AND seq=? AND pos=?",
            params![rule.id, seq, task.pos],
        )?;
        self.bump()?;
        tx.commit()?;
        Ok(created)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    struct Test {
        // Close the directory catalog before the temporary filesystem fixtures.
        c: Catalog,
        source: PathBuf,
        target: PathBuf,
        root: String,
        _tmp: tempfile::TempDir,
    }
    impl Test {
        fn new() -> Result<Self> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().canonicalize()?;
            let source = base.join("原始");
            let target = base.join("归档");
            for path in [&source, &target] {
                fs::create_dir(path)?;
            }
            let c = Catalog::open(&base.join("home"))?;
            let root = c.attach(&source, false)?;
            Ok(Self {
                c,
                source,
                target,
                root,
                _tmp: tmp,
            })
        }
        fn action(&self, v: Value) -> Result<Value> {
            let p = self.c.preview(&v)?;
            self.c.commit(p["plan"].as_str().unwrap())
        }
        fn scan(&self) -> Result<()> {
            self.c.scan(|_| Ok(()))?;
            Ok(())
        }
        fn add(&self, file: &str) -> Result<String> {
            let path = self.source.join(file);
            fs::write(&path, file)?;
            self.scan()?;
            Ok(self.c.db.query_row(
                "SELECT asset FROM live WHERE root=? AND path=?",
                params![self.root, text(&path)?],
                |r| r.get(0),
            )?)
        }
        fn rule(&self, by: &str) -> Result<Rule> {
            self.scan()?;
            let r = self.action(
                json!({"op":"archive-enable","source":self.root,"target":self.target,"by":by}),
            )?;
            self.c.archive_rule(r["archive_rule"].as_str().unwrap())
        }
        fn place(&self, asset: &str, place: &str) -> Result<()> {
            self.action(json!({"op":"edit","asset":asset,"place":place}))?;
            Ok(())
        }
        fn count(&self) -> Result<i64> {
            Ok(self
                .c
                .db
                .query_row("SELECT count(*) FROM published", [], |r| r.get(0))?)
        }
        fn bucket(&self, by: &str, label: &str) -> PathBuf {
            self.target.join(bucket_name(by, &normalized(label)))
        }
        fn restart(self) -> Result<Self> {
            let Self {
                c,
                source,
                target,
                root,
                _tmp,
            } = self;
            let home = c.home.clone();
            drop(c);
            Ok(Self {
                c: Catalog::open(&home)?,
                source,
                target,
                root,
                _tmp,
            })
        }
        fn inject_armed(
            &self,
            r: &Rule,
            seq: i64,
            file: &str,
            label: &str,
            link_exists: bool,
        ) -> Result<PathBuf> {
            let from = self.source.join(file);
            let group = self.bucket(&r.by, label);
            let path = group.join(file);
            if !group.exists() {
                fs::create_dir(&group)?;
                self.c.db.execute(
                    "INSERT INTO buckets VALUES(?,?,?)",
                    params![
                        text(&self.target)?,
                        bucket_name(&r.by, &normalized(label)),
                        identity(&fs::metadata(&group)?)
                    ],
                )?;
            }
            let key = Stamp::at(&from)?.key;
            self.c.db.execute("UPDATE auto_tasks SET state='armed',src=?,dest=?,identity=? WHERE rule=? AND seq=? AND pos=0",params![text(&from)?,text(&path)?,key,r.id,seq])?;
            if link_exists {
                fs::hard_link(&from, &path)?;
            }
            Ok(path)
        }
    }

    #[test]
    fn r03_monotone_baseline_protects_user_removals_and_armed_replay() -> Result<()> {
        let t = Test::new()?;
        let original = t.add("已知.jpg")?;
        t.place(&original, "基线")?;
        let r = t.rule("place")?;
        assert!(!t.bucket("place", "基线").exists());
        let asset = t.add("合影.jpg")?;
        for p in ["杭州", "妈妈"] {
            t.place(&asset, p)?;
        }
        assert_eq!(t.c.run_archive()?[0]["created"], 2);
        let removed = t.bucket("place", "杭州").join("合影.jpg");
        fs::remove_file(&removed)?;
        t.scan()?;
        t.place(&asset, "杭州")?;
        t.place(&asset, "爸爸")?;
        let t = t.restart()?;
        assert_eq!(t.c.run_archive()?[0]["created"], 1);
        assert!(!removed.exists());
        assert_eq!(
            fs::read(t.bucket("place", "爸爸").join("合影.jpg"))?,
            "合影.jpg".as_bytes()
        );
        assert_eq!(t.count()?, 3);
        t.place(&asset, "亲友")?;
        let seq = t.c.archive_rule(&r.id)?.tip;
        let completed = t.inject_armed(&r, seq, "合影.jpg", "亲友", true)?;
        let t = t.restart()?;
        let report = t.c.run_archive()?;
        assert_eq!(report[0]["created"], 0);
        assert_eq!(report[0]["cursor"], seq);
        assert_eq!(t.count()?, 4);
        assert_eq!(
            Stamp::at(&completed)?.key,
            Stamp::at(&t.source.join("合影.jpg"))?.key
        );
        assert!(!removed.exists());
        Ok(())
    }

    #[test]
    fn r03b_serial_order_waits_at_failed_and_uncertain_tasks() -> Result<()> {
        let t = Test::new()?;
        let a = t.add("a.jpg")?;
        let b = t.add("b.jpg")?;
        let r = t.rule("place")?;
        for _ in 0..100 {
            t.scan()?;
        }
        assert_eq!(t.c.run_archive()?[0]["cursor"], 100);
        t.place(&a, "第一")?;
        t.place(&b, "第二")?;
        t.place(&a, "第三")?;
        fs::set_permissions(t.source.join("a.jpg"), fs::Permissions::from_mode(0o666))?;
        let result = t.c.run_archive()?;
        assert_eq!(result[0]["cursor"], 100);
        assert_eq!(result[0]["seq"], 101);
        assert!(!t.bucket("place", "第三").exists());
        assert!(t.c.skip_archive_task(&r.id, 103, 0).is_err());
        fs::set_permissions(t.source.join("a.jpg"), fs::Permissions::from_mode(0o644))?;
        t.scan()?;
        let absent = t.inject_armed(&r, 102, "b.jpg", "第二", true)?;
        fs::remove_file(&absent)?;
        let t = t.restart()?;
        let result = t.c.run_archive()?;
        assert_eq!(result[0]["cursor"], 101);
        assert_eq!(result[0]["error"], "ENTRY_NOT_CONFIRMED");
        assert_eq!(t.count()?, 1);
        assert!(!absent.exists());
        assert!(!t.bucket("place", "第三").exists());
        t.c.skip_archive_task(&r.id, 102, 0)?;
        let result = t.c.run_archive()?;
        assert!(result[0]["cursor"].as_i64().unwrap() >= 103);
        assert_eq!(result[0]["created"], 1);
        assert_eq!(t.count()?, 2);
        assert_eq!(
            Stamp::at(&t.bucket("place", "第三").join("a.jpg"))?.key,
            Stamp::at(&t.source.join("a.jpg"))?.key
        );
        assert!(!absent.exists());
        Ok(())
    }

    #[test]
    fn checkpoint_damage_and_unknown_group_block_disk_writes() -> Result<()> {
        let t = Test::new()?;
        let r = t.rule("kind")?;
        t.add("a.jpg")?;
        t.c.db
            .execute("UPDATE auto_events SET expected=2 WHERE rule=?", [&r.id])?;
        let report = t.c.run_archive()?;
        assert_eq!(report[0]["error"], "ARCHIVE_EVENT_GAP");
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        t.c.db
            .execute("UPDATE auto_events SET expected=1 WHERE rule=?", [&r.id])?;
        fs::create_dir(t.target.join("未知"))?;
        assert_eq!(t.c.run_archive()?[0]["error"], "UNKNOWN_BUCKET");
        assert!(!t.bucket("kind", "图片").exists());
        fs::remove_dir(t.target.join("未知"))?;
        t.c.db.execute(
            "UPDATE auto_rules SET seen_count=seen_count+1 WHERE id=?",
            [&r.id],
        )?;
        assert_eq!(t.c.run_archive()?[0]["error"], "ARCHIVE_BASELINE_MISSING");
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        t.c.db.execute(
            "UPDATE auto_rules SET seen_count=seen_count-1 WHERE id=?",
            [&r.id],
        )?;
        assert_eq!(t.c.run_archive()?[0]["created"], 1);
        let path = t.bucket("kind", "图片");
        fs::rename(&path, t.source.with_file_name("moved"))?;
        t.add("b.jpg")?;
        assert_eq!(t.c.run_archive()?[0]["error"], "BUCKET_CHANGED");
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn stop_on_root_scope_change_and_do_not_backfill_when_resuming() -> Result<()> {
        let t = Test::new()?;
        let r = t.rule("kind")?;
        t.add("a.jpg")?;
        t.c.pause_archive(&r.id)?;
        t.add("暂停.jpg")?;
        assert!(t.c.run_archive()?.is_empty());
        fs::write(t.source.join("未扫描.jpg"), "during pause")?;
        t.c.resume_archive(&r.id)?;
        assert_eq!(t.c.run_archive()?[0]["created"], 1);
        let group = t.bucket("kind", "图片");
        assert!(!group.join("未扫描.jpg").exists());
        assert!(!group.join("暂停.jpg").exists());
        t.add("恢复.jpg")?;
        let mode = fs::metadata(&t.target)?.permissions().mode();
        fs::set_permissions(&t.target, fs::Permissions::from_mode(mode ^ 0o020))?;
        assert_eq!(t.c.run_archive()?[0]["error"], "SHARING_BOUNDARY_CHANGED");
        fs::set_permissions(&t.target, fs::Permissions::from_mode(mode))?;
        let moved = t.target.with_file_name("old");
        fs::rename(&t.target, &moved)?;
        fs::create_dir(&t.target)?;
        assert_eq!(t.c.run_archive()?[0]["error"], "ROOT_CHANGED");
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        fs::remove_dir(&t.target)?;
        fs::rename(moved, &t.target)?;
        assert_eq!(t.c.run_archive()?[0]["created"], 1);
        assert!(group.join("恢复.jpg").exists());
        Ok(())
    }

    #[test]
    fn normalized_alias_is_one_label_and_old_schema_is_migrated() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let db = rusqlite::Connection::open(home.join("index.sqlite"))?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute("UPDATE meta SET rev=17", [])?;
        drop(db);
        let c = Catalog::open(&home)?;
        assert_eq!(c.revision()?, 17);
        assert_eq!(c.archive_status()?, json!([]));
        let t = Test::new()?;
        let asset = t.add("a.txt")?;
        t.rule("place")?;
        for p in [" Évry ", "e\u{301}VRY", "e\u{301}vry"] {
            t.place(&asset, p)?;
        }
        assert_eq!(t.c.run_archive()?[0]["created"], 1);
        assert_eq!(t.count()?, 1);
        Ok(())
    }

    #[test]
    fn backup_hard_link_protects_asset_before_and_after_queuing() -> Result<()> {
        let t = Test::new()?;
        let backup = t.source.with_file_name("protected");
        fs::create_dir(&backup)?;
        t.c.attach(&backup, true)?;
        let r = t.rule("kind")?;
        let work = t.source.join("protected.jpg");
        fs::write(&work, b"protect my other path")?;
        fs::hard_link(&work, backup.join("original"))?;
        t.scan()?;
        assert_eq!(t.c.run_archive()?[0]["created"], 0);
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        t.add("queued.jpg")?;
        let seq = t.c.archive_rule(&r.id)?.tip;
        fs::hard_link(t.source.join("queued.jpg"), backup.join("queued"))?;
        t.scan()?;
        let result = t.c.run_archive()?;
        assert_eq!(result[0]["seq"], seq);
        assert_eq!(result[0]["error"], "SOURCE_UNAVAILABLE_OR_PROTECTED");
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        let manual = t.source.with_file_name("manual");
        fs::create_dir(&manual)?;
        let preview =
            t.c.preview(&json!({"op":"archive","target":manual,"by":"kind"}))?;
        assert_eq!(preview["effects"]["skipped"], 2);
        assert_eq!(preview["effects"]["count"], 0);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_acl_and_cross_volume_are_refused() -> Result<()> {
        let t = Test::new()?;
        let dev = PathBuf::from("/dev").canonicalize()?;
        assert_ne!(fs::metadata(&dev)?.dev(), fs::metadata(&t.source)?.dev());
        assert_eq!(
            link_scope::check_roots(&t.source, &identity(&fs::metadata(&t.source)?), &dev)
                .unwrap_err()
                .to_string(),
            "CROSS_VOLUME"
        );
        let restrict = |p: &Path| -> Result<()> {
            ensure!(
                std::process::Command::new("/bin/chmod")
                    .args(["+a", "everyone deny write"])
                    .arg(p)
                    .status()?
                    .success(),
                "TEST_ACL_UNAVAILABLE"
            );
            Ok(())
        };
        let r = t.rule("kind")?;
        t.add("acl.jpg")?;
        restrict(&t.source.join("acl.jpg"))?;
        t.scan()?;
        let result = t.c.run_archive()?;
        assert_eq!(result[0]["error"], "UNSUPPORTED_ACL");
        assert_eq!(fs::read_dir(&t.target)?.count(), 0);
        let manual = t.source.with_file_name("manual");
        fs::create_dir(&manual)?;
        let preview =
            t.c.preview(&json!({"op":"archive","target":manual,"by":"kind"}))?;
        assert_eq!(preview["effects"]["skipped"], 1);
        t.c.pause_archive(&r.id)?;
        restrict(&t.target)?;
        assert_eq!(
            t.c.resume_archive(&r.id).unwrap_err().to_string(),
            "UNSUPPORTED_ACL"
        );
        Ok(())
    }
}
