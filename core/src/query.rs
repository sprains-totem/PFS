use super::*;
use anyhow::{Context, bail};
use rusqlite::{OptionalExtension, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Filter {
    pub root: Option<String>,
    pub text: String,
    pub kind: Option<String>,
    pub year: Option<String>,
    pub month: Option<String>,
    pub ext: Option<String>,
    pub place: Option<String>,
    pub set: Option<String>,
    pub pinned: bool,
    pub duplicates: bool,
    pub predicate: Option<Value>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub date: String,
    pub kind: String,
    pub ext: String,
    pub place: Option<String>,
    pub note: Option<String>,
    pub links: u64,
    pub known: u64,
    pub online: bool,
    pub protected: bool,
    pub pinned: bool,
    pub rev: i64,
    pub verified: bool,
    pub date_source: String,
}
#[derive(Serialize)]
pub struct Page {
    pub items: Vec<Item>,
    pub cursor: Option<String>,
    pub revision: i64,
}
#[derive(Serialize, Default, Debug)]
pub struct Report {
    pub entries: u64,
    pub records: u64,
    pub empty: u64,
    pub pending: u64,
    pub protected: u64,
    pub logical_bytes: u64,
    pub estimated_free: Option<u64>,
    pub actual_free: Option<u64>,
    pub groups: Vec<Group>,
    pub skipped_changed: u64,
}
#[derive(Serialize, Debug)]
pub struct Group {
    pub hash: String,
    pub size: u64,
    pub logical_bytes: u64,
    pub records: Vec<CopyInfo>,
}
#[derive(Serialize, Debug)]
pub struct CopyInfo {
    pub id: String,
    pub paths: BTreeSet<String>,
    pub protected: bool,
    pub complete: bool,
    pub pinned: bool,
    pub links: u64,
}
pub type Facets = BTreeMap<String, BTreeMap<String, u64>>;

const COLUMNS: &str = "v.asset,v.name,v.path,f.size,v.day,f.kind,f.ext,f.place,f.note,f.links,v.known,v.online,v.protected,f.pinned_rev IS f.rev,f.rev,f.hash IS NOT NULL,CASE WHEN date_override IS NOT NULL THEN '人工更正' WHEN length(taken)>0 THEN 'EXIF' ELSE '修改日期' END";
// A backup may overlap a work root before its first scan, or be disabled.
// All known aliases protect the asset, even for a source-scoped listing.
fn summary() -> String {
    format!(
        "SELECT e.asset,min(e.path) path,e.name,count(DISTINCT e.path) known,
 sum(e.status='online')>0 online,
 COALESCE(f.date_override,nullif(f.taken,''),date(f.modified,'unixepoch','localtime'),'') day,
 EXISTS(SELECT 1 FROM roots r WHERE r.role='backup' AND EXISTS(
   SELECT 1 FROM entries b WHERE b.asset=e.asset AND b.missing=0
   AND (b.root=r.id OR substr(b.path,1,length(r.path)+1)=r.path||'{separator}'))) protected
 FROM live e JOIN files f ON f.id=e.asset",
        separator = std::path::MAIN_SEPARATOR
    )
}
fn item(r: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        name: r.get(1)?,
        path: r.get(2)?,
        size: r.get(3)?,
        date: r.get(4)?,
        kind: r.get(5)?,
        ext: r.get(6)?,
        place: r.get(7)?,
        note: r.get(8)?,
        links: r.get(9)?,
        known: r.get(10)?,
        online: r.get(11)?,
        protected: r.get(12)?,
        pinned: r.get(13)?,
        rev: r.get(14)?,
        verified: r.get(15)?,
        date_source: r.get(16)?,
    })
}
fn field(key: &str) -> Result<&'static str> {
    Ok(match key {
        "core.kind" => "f.kind",
        "core.ext" => "f.ext",
        "core.size" => "f.size",
        "core.when" => "v.day",
        "photo.place" => "nullif(f.place,'')",
        "core.year" => "substr(v.day,1,4)",
        "core.month" => "substr(v.day,6,2)",
        "core.name" => "v.name",
        "note" => "f.note",
        _ => bail!("RULE_UNAVAILABLE"),
    })
}
fn predicate(node: &Value, bind: &mut Vec<Sql>, depth: u8, left: &mut i32) -> Result<String> {
    ensure!(depth <= 8 && node.is_object(), "RULE_UNAVAILABLE");
    for (key, op) in [("all", " AND "), ("any", " OR ")] {
        if let Some(children) = node.get(key) {
            let children = children.as_array().context("RULE_UNAVAILABLE")?;
            ensure!(
                node.as_object().unwrap().len() == 1
                    && !children.is_empty()
                    && children.len() <= 64,
                "RULE_UNAVAILABLE"
            );
            return Ok(format!(
                "({})",
                children
                    .iter()
                    .map(|c| predicate(c, bind, depth + 1, left))
                    .collect::<Result<Vec<_>>>()?
                    .join(op)
            ));
        }
    }
    if let Some(n) = node.get("not") {
        ensure!(node.as_object().unwrap().len() == 1, "RULE_UNAVAILABLE");
        return Ok(format!("NOT ({})", predicate(n, bind, depth + 1, left)?));
    }
    *left -= 1;
    ensure!(*left >= 0, "RULE_UNAVAILABLE");
    let k = node["field"].as_str().context("RULE_UNAVAILABLE")?;
    let column = field(k)?;
    let mut param = |v: &Value| -> Result<()> {
        bind.push(if k == "core.size" {
            Sql::Integer(v.as_i64().context("RULE_UNAVAILABLE")?)
        } else {
            Sql::Text(v.as_str().context("RULE_UNAVAILABLE")?.to_owned())
        });
        Ok(())
    };
    let v = &node["value"];
    Ok(match node["op"].as_str().unwrap_or("") {
        "eq" => {
            param(v)?;
            format!("{column}=?")
        }
        "is_unknown" => format!("{column} IS NULL"),
        "exists" => format!("{column} IS NOT NULL"),
        "text" => {
            param(v)?;
            format!("instr(lower({column}),lower(?))>0")
        }
        "prefix" => {
            param(v)?;
            format!("instr({column},?)=1")
        }
        "range" => {
            ensure!(
                v.as_array().is_some_and(|a| a.len() == 2),
                "RULE_UNAVAILABLE"
            );
            param(&v[0])?;
            param(&v[1])?;
            format!("({column}>=? AND {column}<?)")
        }
        "calendar_year" if k == "core.when" => {
            param(&Value::String(
                v.as_i64().context("RULE_UNAVAILABLE")?.to_string(),
            ))?;
            "substr(v.day,1,4)=?".into()
        }
        "in" => {
            let list = v.as_array().context("RULE_UNAVAILABLE")?;
            ensure!((1..=256).contains(&list.len()), "RULE_UNAVAILABLE");
            for elem in list {
                param(elem)?;
            }
            format!("{column} IN ({})", vec!["?"; list.len()].join(","))
        }
        _ => bail!("RULE_UNAVAILABLE"),
    })
}
impl Catalog {
    pub(crate) fn refresh(&self) -> Result<()> {
        self.db.execute("DELETE FROM visible", [])?;
        self.db.execute(
            &format!("INSERT INTO visible {} GROUP BY e.asset", summary()),
            [],
        )?;
        self.bump()
    }
    fn compile(&self, filter: &Filter) -> Result<(String, Vec<Sql>)> {
        let mut args = vec![];
        let from = if let Some(root) = &filter.root {
            ensure!(
                self.sources()?
                    .iter()
                    .any(|r| r.id == *root && !matches!(r.status.as_str(), "disabled" | "denied")),
                "PERMISSION_REQUIRED"
            );
            args.push(Sql::Text(root.clone()));
            format!("({} WHERE e.root=? GROUP BY e.asset)", summary())
        } else {
            "visible".into()
        };
        let mut sql = format!("FROM {from} v JOIN files f ON f.id=v.asset WHERE 1");
        for (key, value) in [
            ("core.kind", &filter.kind),
            ("core.year", &filter.year),
            ("core.month", &filter.month),
            ("core.ext", &filter.ext),
            ("photo.place", &filter.place),
        ] {
            if let Some(value) = value {
                sql += &format!(" AND coalesce({},'')=?", field(key)?);
                args.push(Sql::Text(value.clone()));
            }
        }
        if !filter.text.is_empty() {
            sql += " AND (instr(lower(f.note),lower(?))>0 OR instr(lower(f.place),lower(?))>0 OR EXISTS(SELECT 1 FROM live l WHERE l.asset=v.asset AND instr(lower(l.name),lower(?))>0";
            args.extend(vec![Sql::Text(filter.text.clone()); 3]);
            if let Some(root) = &filter.root {
                sql += " AND l.root=?";
                args.push(Sql::Text(root.clone()));
            }
            sql += "))";
        }
        if filter.pinned {
            sql += " AND f.rev=f.pinned_rev";
        }
        if let Some(set) = &filter.set {
            ensure!(
                self.db
                    .query_row(
                        "SELECT 1 FROM sets WHERE id=? AND rule IS NULL",
                        [set],
                        |_| Ok(())
                    )
                    .optional()?
                    .is_some(),
                "RULE_UNAVAILABLE"
            );
            sql += " AND v.asset IN (SELECT asset FROM members WHERE set_id=?)";
            args.push(Sql::Text(set.clone()));
        }
        if let Some(expr) = &filter.predicate {
            sql += " AND ";
            sql += &predicate(expr, &mut args, 1, &mut 64)?;
        }
        if filter.duplicates {
            sql += " AND v.online AND f.hash IS NOT NULL AND EXISTS(SELECT 1 FROM files other JOIN live other_e ON other_e.asset=other.id WHERE other_e.status='online' AND other.size=f.size AND other.hash=f.hash AND other.id<>v.asset";
            if let Some(root) = &filter.root {
                sql += " AND other_e.root=?";
                args.push(Sql::Text(root.clone()));
            }
            sql += ")";
        }
        Ok((sql, args))
    }
    pub fn query(&self, filter: &Filter, cursor: Option<&str>, limit: usize) -> Result<Page> {
        ensure!((1..=100).contains(&limit), "INVALID_PAGE");
        let (mut sql, mut args) = self.compile(filter)?;
        let revision = self.revision()?;
        let prefix = format!("{}:{}", revision, digest(serde_json::to_vec(filter)?));
        if let Some(cursor) = cursor {
            let v: Vec<_> = cursor.split(':').collect();
            ensure!(
                v.len() == 4 && cursor.starts_with(&format!("{prefix}:")),
                "CURSOR_EXPIRED"
            );
            sql += " AND (v.day,v.asset)<(?,?)";
            args.push(Sql::Text(v[2].into()));
            args.push(Sql::Text(v[3].into()));
        }
        let mut q = self.db.prepare(&format!(
            "SELECT {COLUMNS} {sql} ORDER BY v.day DESC,v.asset DESC LIMIT {}",
            limit + 1
        ))?;
        let mut items = q
            .query_map(params_from_iter(args), item)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let cursor = if items.len() > limit {
            items.pop();
            let last = items.last().unwrap();
            Some(format!("{prefix}:{}:{}", last.date, last.id))
        } else {
            None
        };
        Ok(Page {
            items,
            cursor,
            revision,
        })
    }
    pub fn facets(&self, filter: &Filter) -> Result<Value> {
        let key = digest(serde_json::to_vec(filter)?);
        let cached: Option<String> = self
            .db
            .query_row("SELECT data FROM facet_cache WHERE key=?", [&key], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(v) = cached {
            return Ok(serde_json::from_str(&v)?);
        }
        let result = self.uncached_facets(filter)?;
        let data = serde_json::to_string(&result)?;
        if data.len() <= 65536 {
            self.db.execute("DELETE FROM facet_cache WHERE rowid IN (SELECT rowid FROM facet_cache ORDER BY rowid DESC LIMIT -1 OFFSET 31)",[])?;
            self.db
                .execute("INSERT INTO facet_cache VALUES(?,?)", [key, data])?;
        }
        Ok(result)
    }
    pub fn uncached_facets(&self, filter: &Filter) -> Result<Value> {
        let (sql, args) = self.compile(filter)?;
        let mut q=self.db.prepare(&format!("SELECT f.kind,substr(v.day,1,4),substr(v.day,6,2),f.ext,coalesce(f.place,''),count(*),sum(f.size) {sql} GROUP BY 1,2,3,4,5"))?;
        let mut rows = q.query(params_from_iter(args))?;
        let mut map = Facets::new();
        let mut total = 0u64;
        let mut bytes = 0u64;
        while let Some(r) = rows.next()? {
            let n: u64 = r.get(5)?;
            total += n;
            bytes += r.get::<_, u64>(6)?;
            for (i, key) in ["kind", "year", "month", "ext", "place"].iter().enumerate() {
                *map.entry(key.to_string())
                    .or_default()
                    .entry(r.get(i)?)
                    .or_default() += n;
            }
        }
        Ok(json!({"total":total,"bytes":bytes,"facets":map}))
    }
    pub fn details(&self, asset: &str, root: Option<&str>) -> Result<Value> {
        let mut paths=self.db.prepare("SELECT DISTINCT path FROM live WHERE asset=?1 AND (?2 IS NULL OR root=?2) ORDER BY path")?;
        let paths = paths
            .query_map(params![asset, root], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(!paths.is_empty(), "PERMISSION_REQUIRED");
        let sets = self
            .db
            .prepare("SELECT set_id FROM members WHERE asset=?")?
            .query_map([asset], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let links: u64 = self
            .db
            .query_row("SELECT links FROM files WHERE id=?", [asset], |r| r.get(0))?;
        Ok(
            json!({"known":paths.len(),"links":links,"paths":paths,"sets":sets,"complete":links==paths.len() as u64}),
        )
    }
    pub fn collections(&self) -> Result<Vec<Value>> {
        self.db.prepare("SELECT id,name,rule FROM sets ORDER BY name")?.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?)))?.map(|row|{let (id,name,rule)=row?;Ok(json!({"id":id,"name":name,"rule":rule.map(|s|serde_json::from_str::<Value>(&s)).transpose()?}))}).collect::<Result<Vec<_>>>()
    }
    pub fn duplicates(&self, root: Option<&str>) -> Result<Report> {
        let mut report = Report::default();
        let mut groups: BTreeMap<(u64, String), BTreeMap<String, CopyInfo>> = BTreeMap::new();
        let mut q=self.db.prepare("SELECT f.id,f.identity,f.size,f.stamp,f.links,f.modified,f.hash,v.protected,f.pinned_rev IS f.rev,e.path
         FROM live e JOIN files f ON e.asset=f.id JOIN visible v ON v.asset=f.id WHERE e.status='online' AND (? IS NULL OR e.root=?) GROUP BY f.id,e.path ORDER BY f.id")?;
        let mut rows = q.query(params![root, root])?;
        let mut last = String::new();
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let s = row_stamp(r, 1)?;
            let path: String = r.get(9)?;
            let protected = r.get(7)?;
            let pinned = r.get(8)?;
            let hash: Option<String> = r.get(6)?;
            if Stamp::at(Path::new(&path)).ok() != Some(s.clone()) {
                report.skipped_changed += 1;
                continue;
            }
            report.entries += 1;
            if last != id {
                report.records += 1;
                report.protected += u64::from(protected);
                report.empty += u64::from(s.size == 0);
                report.pending += u64::from(s.size != 0 && hash.is_none());
                last = id.clone();
            }
            if let Some(hash) = hash {
                groups
                    .entry((s.size, hash))
                    .or_default()
                    .entry(id.clone())
                    .or_insert_with(|| CopyInfo {
                        id,
                        paths: BTreeSet::new(),
                        protected,
                        complete: false,
                        pinned,
                        links: s.links,
                    })
                    .paths
                    .insert(path);
            }
        }
        for ((size, hash), map) in groups {
            if map.len() < 2 {
                continue;
            }
            let mut records: Vec<_> = map.into_values().collect();
            for c in &mut records {
                c.complete = c.paths.len() as u64 == c.links;
            }
            let work = records.iter().filter(|c| !c.protected).count();
            let candidates = records
                .iter()
                .filter(|c| !c.protected && c.complete && !c.pinned)
                .count();
            let logical_bytes = size * work.saturating_sub(1).min(candidates) as u64;
            report.logical_bytes += logical_bytes;
            report.groups.push(Group {
                hash,
                size,
                logical_bytes,
                records,
            });
        }
        report
            .groups
            .sort_by_key(|g| std::cmp::Reverse(g.logical_bytes));
        Ok(report)
    }
    pub(crate) fn selected(&self, filter: &Filter) -> Result<Vec<Item>> {
        let (sql, args) = self.compile(filter)?;
        let mut q = self
            .db
            .prepare(&format!("SELECT {COLUMNS} {sql} ORDER BY v.asset"))?;
        Ok(q.query_map(params_from_iter(args), item)?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn manage(&self, action: &Value) -> Result<Value> {
        let op = action["op"].as_str().context("INVALID_COMMAND")?;
        let asset = action["asset"].as_str().unwrap_or_default();
        if matches!(op, "edit" | "pin" | "join" | "leave") {
            self.db
                .query_row("SELECT 1 FROM visible WHERE asset=?", [asset], |_| Ok(()))
                .context("PERMISSION_REQUIRED")?;
        }
        match op {
            "edit" => {
                for (key, col) in [
                    ("place", "place"),
                    ("date", "date_override"),
                    ("note", "note"),
                ] {
                    if let Some(v) = action.get(key) {
                        let content = if v.is_null() {
                            None
                        } else {
                            Some(v.as_str().context("INVALID_VALUE")?)
                        };
                        if key == "date"
                            && let Some(date) = content
                        {
                            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")?;
                        }
                        self.db.execute(
                            &format!("UPDATE files SET {col}=? WHERE id=?"),
                            params![content, asset],
                        )?;
                    }
                }
                self.db.execute("UPDATE visible SET day=(SELECT coalesce(date_override,nullif(taken,''),date(modified,'unixepoch','localtime'),'') FROM files WHERE id=?1) WHERE asset=?1",[asset])?;
            }
            "pin" => {
                self.db.execute(
                    "UPDATE files SET pinned_rev=CASE WHEN ? THEN rev END WHERE id=?",
                    params![action["value"].as_bool().context("INVALID_VALUE")?, asset],
                )?;
            }
            "save" => {
                let name = action["name"].as_str().context("INVALID_NAME")?.trim();
                ensure!(!name.is_empty() && name.len() <= 200, "INVALID_NAME");
                let key = id();
                let filter: Option<Filter> = action
                    .get("filter")
                    .filter(|x| !x.is_null())
                    .map(|f| serde_json::from_value(f.clone()))
                    .transpose()?;
                let dynamic = action["dynamic"] == true;
                ensure!(!dynamic || filter.is_some(), "RULE_UNAVAILABLE");
                self.db.execute(
                    "INSERT INTO sets VALUES(?,?,?)",
                    params![
                        key,
                        name,
                        if dynamic {
                            Some(serde_json::to_string(&filter)?)
                        } else {
                            None
                        }
                    ],
                )?;
                if let Some(filter) = filter {
                    let (sql, args) = self.compile(&filter)?;
                    if !dynamic {
                        let mut bound = vec![Sql::Text(key.clone())];
                        bound.extend(args);
                        self.db.execute(
                            &format!("INSERT INTO members SELECT ?,v.asset {sql}"),
                            params_from_iter(bound),
                        )?;
                    }
                }
                return Ok(json!({"id":key}));
            }
            "join" | "leave" | "forget" => {
                let set = action["set"].as_str().context("UNKNOWN_SET")?;
                if op == "forget" {
                    ensure!(
                        self.db.execute("DELETE FROM sets WHERE id=?", [set])? == 1,
                        "UNKNOWN_SET"
                    );
                } else {
                    self.db
                        .query_row(
                            "SELECT 1 FROM sets WHERE id=? AND rule IS NULL",
                            [set],
                            |_| Ok(()),
                        )
                        .context("READ_ONLY_VIEW")?;
                    self.db.execute(
                        if op == "join" {
                            "INSERT OR IGNORE INTO members VALUES(?,?)"
                        } else {
                            "DELETE FROM members WHERE set_id=? AND asset=?"
                        },
                        [set, asset],
                    )?;
                }
            }
            _ => bail!("READ_ONLY_VIEW"),
        }
        Ok(json!({"ok":true}))
    }
}
