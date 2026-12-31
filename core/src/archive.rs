use super::*;
use crate::link_scope;
use anyhow::{Context, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use unicode_normalization::UnicodeNormalization;

#[derive(Serialize, Deserialize)]
struct Link {
    asset: String,
    src: PathBuf,
    dest: PathBuf,
    bucket: String,
    stamp: Stamp,
}
pub(crate) fn safe_name(s: &str) -> String {
    let name: String = s
        .nfc()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut result = name.trim_matches([' ', '.']).to_owned();
    while result.len() > 190 {
        result.pop();
    }
    if result.is_empty() {
        "未分类".into()
    } else {
        result
    }
}
pub(crate) fn disambiguate(name: &str, suffix: &str) -> String {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        format!("{stem}~{suffix}.{ext}")
    } else {
        format!("{name}~{suffix}")
    }
}
impl Catalog {
    /// Store the expanded input. An operation ID is the plan UUID, including on retry.
    pub fn preview(&self, request: &Value) -> Result<Value> {
        let op = request["op"].as_str().context("INVALID_COMMAND")?;
        let mut effect = json!({"count":1,"writes_source":false});
        let intent = match op {
            "archive-enable" => {
                ensure!(platform::ARCHIVE_LINKS, "UNSUPPORTED_ARCHIVE_LINKS");
                effect = json!({"count":0,"writes_source":false,"shared_writes":true});
                self.validate_auto_request(request)?
            }
            "archive" => {
                ensure!(platform::ARCHIVE_LINKS, "UNSUPPORTED_ARCHIVE_LINKS");
                let root = Path::new(request["target"].as_str().context("INVALID_DESTINATION")?)
                    .canonicalize()?;
                let rule = request["by"].as_str().context("INVALID_RULE")?;
                let filter: Filter =
                    serde_json::from_value(request.get("filter").cloned().unwrap_or(json!({})))?;
                let (links, skipped) = self.plan_links(&root, rule, &filter)?;
                effect = json!({"count":links.len(),"skipped":skipped,"writes_source":false,"shared_writes":true,
                 "sample":links.iter().take(5).map(|l|&l.dest).collect::<Vec<_>>()});
                json!({"op":op,"root":root,"rule":rule,"identity":platform::identity_at(&root)?,"links":links})
            }
            "pin" | "edit" | "join" | "leave" | "forget" | "save" => {
                if op == "save"
                    && let Some(filter) = request.get("filter").filter(|f| !f.is_null())
                {
                    effect["count"] =
                        self.facets(&serde_json::from_value(filter.clone())?)?["total"].clone();
                }
                // Validate the command without committing any database change.
                let tx = self.db.unchecked_transaction()?;
                self.manage(request)?;
                tx.rollback()?;
                request.clone()
            }
            _ => bail!("READ_ONLY_VIEW"),
        };
        let key = id();
        let rev = self.revision()?;
        let expires = now() + 600_000;
        self.db.execute(
            "INSERT INTO plans(id,rev,expires,intent) VALUES(?,?,?,?)",
            params![key, rev, expires, serde_json::to_string(&intent)?],
        )?;
        Ok(json!({"plan":key,"revision":rev,"expires":expires,"effects":effect}))
    }
    pub fn commit(&self, plan: &str) -> Result<Value> {
        let (rev, expires, input, state, receipt): (i64, i64, String, String, Option<String>) =
            self.db
                .query_row(
                    "SELECT rev,expires,intent,state,receipt FROM plans WHERE id=?",
                    [plan],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .context("UNKNOWN_PLAN")?;
        if let Some(result) = receipt {
            return Ok(serde_json::from_str(&result)?);
        }
        let action: Value = serde_json::from_str(&input)?;
        if state == "preview" {
            ensure!(expires >= now() && self.revision()? == rev, "STALE_PLAN");
        }
        if action["op"] == "archive" {
            ensure!(platform::ARCHIVE_LINKS, "UNSUPPORTED_ARCHIVE_LINKS");
            let root = Path::new(action["root"].as_str().context("INVALID_PLAN")?);
            ensure!(
                platform::identity_at(root)? == action["identity"],
                "ROOT_CHANGED"
            );
            self.guard_output(root)?;
            let links: Vec<Link> = serde_json::from_value(action["links"].clone())?;
            let rule = action["rule"].as_str().context("INVALID_PLAN")?;
            if state == "preview" {
                for l in &links {
                    let f = l.stamp.open(&l.src)?;
                    let dir = safe_child(root, Path::new(&l.bucket))?;
                    self.check_bucket(root, &l.bucket, &dir)?;
                    let boundary = if dir.try_exists()? {
                        dir.as_path()
                    } else {
                        root
                    };
                    link_scope::check_link(&f, &l.src, boundary, &l.stamp)?;
                    ensure!(
                        fs::symlink_metadata(&l.dest)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                        "STALE_PLAN"
                    );
                }
                let tx = self.db.unchecked_transaction()?;
                ensure!(
                    tx.query_row(
                        "SELECT count(*) FROM plans WHERE state='applying'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )? == 0,
                    "NEEDS_REVIEW"
                );
                tx.execute(
                    "INSERT OR IGNORE INTO projections VALUES(?,?)",
                    params![text(root)?, platform::identity_at(root)?],
                )?;
                tx.execute("UPDATE plans SET state='applying' WHERE id=?", [plan])?;
                for i in 0..links.len() {
                    tx.execute("INSERT INTO actions VALUES(?,?,'queued')", params![plan, i])?;
                }
                self.bump()?;
                tx.commit()?;
            }
            for (pos, l) in links.iter().enumerate() {
                self.apply_link(plan, pos, root, rule, l)?;
            }
            let tx = self.db.unchecked_transaction()?;
            let value = json!({"plan":plan,"state":"committed_local","count":links.len()});
            self.finish(plan, &value)?;
            tx.commit()?;
            Ok(value)
        } else {
            let tx = self.db.unchecked_transaction()?;
            let mut result = if action["op"] == "archive-enable" {
                self.enable_auto_archive(&action)?
            } else {
                let result = self.manage(&action)?;
                if action["op"] == "edit"
                    && (action.get("place").is_some() || action.get("date").is_some())
                {
                    self.queue_archive_observations(false, action["asset"].as_str())?;
                }
                result
            };
            result["plan"] = json!(plan);
            result["state"] = json!("committed_local");
            self.finish(plan, &result)?;
            tx.commit()?;
            Ok(result)
        }
    }
    fn finish(&self, plan: &str, v: &Value) -> Result<()> {
        self.db.execute(
            "UPDATE plans SET state='done',receipt=? WHERE id=?",
            params![serde_json::to_string(v)?, plan],
        )?;
        self.bump()
    }
    fn plan_links(&self, root: &Path, rule: &str, filter: &Filter) -> Result<(Vec<Link>, usize)> {
        self.guard_output(root)?;
        ensure!(
            self.db.query_row(
                "SELECT count(*) FROM auto_rules WHERE target=?",
                [text(root)?],
                |r| r.get::<_, u64>(0)
            )? == 0,
            "AUTOMATIC_ARCHIVE_TARGET"
        );
        #[cfg(unix)]
        let meta = fs::metadata(root)?;
        let existing: Option<String> = self
            .db
            .query_row(
                "SELECT identity FROM projections WHERE root=?",
                [text(root)?],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(k) = existing {
            ensure!(k == platform::identity_at(root)?, "ROOT_CHANGED");
        } else {
            self.guard_root(root)?;
            ensure!(fs::read_dir(root)?.next().is_none(), "NOT_EMPTY");
        }
        let mut links = vec![];
        let mut skipped = 0;
        let mut names = HashSet::new();
        for item in self.selected(filter)? {
            let label = match rule {
                "year" => item.date.get(..4).unwrap_or_default(),
                "kind" => &item.kind,
                "place" => item.place.as_deref().unwrap_or_default(),
                _ => bail!("INVALID_RULE"),
            };
            if !item.online || item.protected || label.is_empty() {
                skipped += 1;
                continue;
            }
            let bucket = safe_name(label);
            let known = self
                .db
                .query_row(
                    "SELECT 1 FROM published WHERE root=? AND rule=? AND asset=? AND bucket=?",
                    params![text(root)?, rule, item.id, bucket],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if known {
                skipped += 1;
                continue;
            }
            let dir = safe_child(root, Path::new(&bucket))?;
            self.check_bucket(root, &bucket, &dir)?;
            let src = PathBuf::from(&item.path);
            #[cfg(unix)]
            if fs::metadata(&src)?.dev() != meta.dev() {
                skipped += 1;
                continue;
            }
            let stamp = self.db.query_row(
                "SELECT identity,size,stamp,links,modified FROM files WHERE id=?",
                [&item.id],
                |r| row_stamp(r, 0),
            )?;
            let f = stamp.open(&src)?;
            let boundary = if dir.try_exists()? {
                dir.as_path()
            } else {
                root
            };
            if link_scope::check_link(&f, &src, boundary, &stamp).is_err() {
                skipped += 1;
                continue;
            }
            let name = safe_name(&item.name);
            let mut dest = dir.join(&name);
            for len in [8, 16, 36] {
                if !dest.try_exists()? && !names.contains(&text(&dest)?.to_lowercase()) {
                    break;
                }
                dest = dir.join(disambiguate(&name, &item.id[..len]));
            }
            ensure!(
                !dest.try_exists()? && names.insert(text(&dest)?.to_lowercase()),
                "NAME_CONFLICT"
            );
            links.push(Link {
                asset: item.id,
                src,
                dest,
                bucket,
                stamp,
            });
        }
        Ok((links, skipped))
    }
    pub(crate) fn check_bucket(&self, root: &Path, bucket: &str, dir: &Path) -> Result<()> {
        let known: Option<String> = self
            .db
            .query_row(
                "SELECT identity FROM buckets WHERE root=? AND label=?",
                params![text(root)?, bucket],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(k) = known {
            ensure!(
                fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !platform::is_link(&m))
                    && platform::identity_at(dir).is_ok_and(|identity| identity == k),
                "BUCKET_CHANGED"
            );
        } else {
            ensure!(!dir.try_exists()?, "UNKNOWN_BUCKET");
        }
        Ok(())
    }
    fn apply_link(&self, plan: &str, pos: usize, root: &Path, rule: &str, l: &Link) -> Result<()> {
        let state: String = self.db.query_row(
            "SELECT state FROM actions WHERE plan=? AND position=?",
            params![plan, pos],
            |r| r.get(0),
        )?;
        if state == "done" {
            return Ok(());
        }
        let dir = safe_child(root, Path::new(&l.bucket))?;
        ensure!(l.dest.parent() == Some(&dir), "INVALID_PLAN");
        self.check_bucket(root, &l.bucket, &dir)?;
        if state == "queued" {
            ensure!(self.db.query_row("SELECT 1 FROM live WHERE asset=? AND path=? AND status='online' AND role='work'",params![l.asset,text(&l.src)?],|_|Ok(())).optional()?.is_some(),"PERMISSION_REQUIRED");
            let f = l.stamp.open(&l.src)?;
            let boundary = if dir.try_exists()? {
                dir.as_path()
            } else {
                root
            };
            link_scope::check_link(&f, &l.src, boundary, &l.stamp)?;
            if !dir.try_exists()? {
                let root_handle = link_scope::open_dir(root)?;
                link_scope::create_child(&root_handle, root, &link_scope::component(&dir)?)?;
                self.db.execute(
                    "INSERT INTO buckets VALUES(?,?,?)",
                    params![text(root)?, l.bucket, platform::identity_at(&dir)?],
                )?;
            }
            self.db.execute(
                "UPDATE actions SET state='started' WHERE plan=? AND position=?",
                params![plan, pos],
            )?;
            // A failed or interrupted link is never blindly retried.
            let (from, to) = link_scope::check_link(&f, &l.src, &dir, &l.stamp)?;
            self.check_bucket(root, &l.bucket, &dir)?;
            link_scope::hard_link(&from, &l.src, &to, &l.dest)?;
        }
        let current = Stamp::at(&l.dest).context("NEEDS_REVIEW")?;
        ensure!(
            current.key == l.stamp.key && Stamp::at(&l.src)? == current,
            "NEEDS_REVIEW"
        );
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO published VALUES(?,?,?,?,?,?)",
            params![
                text(root)?,
                rule,
                l.asset,
                l.bucket,
                text(&l.dest)?,
                current.key
            ],
        )?;
        // ctime can change on link(). Invalidate the digest, never infer unchanged bytes.
        tx.execute(
            "UPDATE files SET links=?,stamp=?,hash=NULL,verified=NULL WHERE id=? AND identity=?",
            params![current.links, current.changed, l.asset, current.key],
        )?;
        tx.execute(
            "UPDATE actions SET state='done' WHERE plan=? AND position=?",
            params![plan, pos],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn reconcile(&self) -> Result<Vec<Value>> {
        let mut result = vec![];
        let mut q = self
            .db
            .prepare("SELECT asset,path,identity FROM published ORDER BY path")?;
        for r in q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (asset, path, key) = r?;
            let state = match Stamp::at(Path::new(&path)) {
                Ok(s) if s.key == key => "present",
                Ok(_) => "split",
                Err(_) => "unavailable",
            };
            result.push(json!({"asset":asset,"path":path,"state":state}));
        }
        for plan in self
            .db
            .prepare("SELECT id FROM plans WHERE state='applying'")?
            .query_map([], |r| r.get::<_, String>(0))?
        {
            result.push(json!({"state":"needs_review","plan":plan?}));
        }
        Ok(result)
    }
}
