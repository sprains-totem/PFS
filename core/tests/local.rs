#![cfg(feature = "catalog")]
use anyhow::Result;
use pfs_core::*;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tempfile::{TempDir, tempdir};

struct Space {
    src: PathBuf,
    bak: PathBuf,
    #[cfg(unix)]
    target: PathBuf,
    c: Catalog,
    root: String,
    _temp: TempDir,
}
impl Space {
    fn new() -> Result<Self> {
        let t = tempdir()?;
        let p = t.path().canonicalize()?;
        let (src, bak, target) = (p.join("原始位置"), p.join("备份"), p.join("分类"));
        for f in [&src, &bak, &target] {
            fs::create_dir(f)?;
        }
        let c = Catalog::open(&p.join("home"))?;
        let root = c.attach(&src, false)?;
        Ok(Self {
            _temp: t,
            src,
            bak,
            #[cfg(unix)]
            target,
            c,
            root,
        })
    }
    fn scan(&self) -> Result<Scan> {
        self.c.scan(|_| Ok(()))
    }
    fn exec(&self, v: Value) -> Result<Value> {
        let p = self.c.preview(&v)?;
        self.c.commit(p["plan"].as_str().unwrap())
    }
    fn all(&self) -> Result<Vec<Item>> {
        Ok(self.c.query(&Filter::default(), None, 100)?.items)
    }
}
#[test]
fn d01_d02_d10_d11() -> Result<()> {
    let s = Space::new()?;
    let p = s.src.join("原件.jpg");
    fs::write(&p, b"hello")?;
    let nest = s.src.join("同名");
    fs::create_dir(&nest)?;
    for i in 0..5 {
        fs::hard_link(&p, nest.join(format!("{i}.jpg")))?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&s.src, nest.join("循环"))?;
    let inner = s.c.attach(&nest, false)?;
    assert_eq!(s.scan()?.reads, 0);
    assert_eq!(s.all()?.len(), 1);
    let id = s.all()?[0].id.clone();
    assert_eq!(s.c.details(&id, None)?["known"], 6);
    fs::copy(&p, s.src.join("副本.jpg"))?;
    fs::copy(&p, s.bak.join("备份.jpg"))?;
    s.c.attach(&s.bak, true)?;
    let scan = s.scan()?;
    assert_eq!(scan.reads, 3);
    assert_eq!(scan.bytes, 15);
    let report = s.c.duplicates(None)?;
    assert_eq!(
        (
            report.logical_bytes,
            report.entries,
            report.records,
            report.protected
        ),
        (5, 8, 3, 1)
    );
    assert_eq!(s.scan()?.reads, 0);
    fs::remove_file(nest.join("0.jpg"))?;
    s.scan()?;
    assert_eq!(s.c.details(&id, None)?["known"], 5);
    assert_eq!(s.c.duplicates(Some(&inner))?.groups.len(), 0);
    s.c.disable(&s.root)?;
    assert_eq!(s.c.details(&id, None)?["known"], 4);
    assert_eq!(s.c.duplicates(None)?.logical_bytes, 0);
    s.c.disable(&inner)?;
    assert!(s.c.details(&id, None).is_err());
    assert_eq!(s.all()?.len(), 1);
    Ok(())
}
#[test]
fn d03_d13() -> Result<()> {
    let s = Space::new()?;
    let mut bytes = vec![4; 8 * 1024 * 1024];
    s.c.attach(&s.bak, true)?;
    fs::write(s.bak.join("backup"), &bytes)?;
    for n in 1..=3 {
        fs::write(s.src.join(n.to_string()), &bytes)?;
        s.scan()?;
        assert_eq!(s.c.duplicates(None)?.logical_bytes, (n - 1) * 8388608);
    }
    bytes[1234567] = 5;
    fs::write(s.src.join("3"), &bytes)?;
    s.scan()?;
    let report = s.c.duplicates(None)?;
    assert_eq!(report.groups[0].records.len(), 3);
    assert_eq!(report.logical_bytes, 8388608);
    assert_eq!(report.estimated_free, None);
    fs::write(s.src.join("1"), "")?;
    assert!(s.c.duplicates(None)?.skipped_changed > 0);
    s.scan()?;
    assert_eq!(s.c.duplicates(None)?.empty, 1);
    Ok(())
}
#[test]
fn rules_page_and_relations() -> Result<()> {
    let s = Space::new()?;
    for name in ["a.jpg", "b.png", "c.pdf"] {
        fs::write(s.src.join(name), name)?;
    }
    s.scan()?;
    let page = s.c.query(&Filter::default(), None, 2)?;
    let cursor = page.cursor.as_deref();
    assert_eq!(s.c.query(&Filter::default(), cursor, 2)?.items.len(), 1);
    let asset = &page.items[0].id;
    s.exec(json!({"op":"edit","asset":asset,"date":"2026-05-02","place":"杭州"}))?;
    assert!(s.c.query(&Filter::default(), cursor, 2).is_err());
    let a = json!({"field":"photo.place","op":"eq","value":"杭州"});
    let b = json!({"field":"core.when","op":"calendar_year","value":2026});
    for node in [json!({"all":[a,b]}), json!({"all":[b,a]})] {
        let f = Filter {
            predicate: Some(node),
            ..Default::default()
        };
        assert_eq!(s.c.facets(&f)?["total"], 1);
        assert_eq!(s.c.query(&f, None, 1)?.items[0].id, *asset);
    }
    let unknown = Filter {
        predicate: Some(json!({"not":a})),
        ..Default::default()
    };
    assert_eq!(s.c.facets(&unknown)?["total"], 0);
    let set = s.exec(json!({"op":"save","name":"杭州旅行","filter":{"place":"杭州"}}))?;
    let set_id = &set["id"];
    assert_eq!(s.c.details(asset, None)?["sets"][0], *set_id);
    s.exec(json!({"op":"leave","set":set_id,"asset":asset}))?;
    assert_eq!(s.all()?.len(), 3);
    assert!(s.c.preview(&json!({"op":"delete","asset":asset})).is_err());
    assert!(
        s.c.facets(&Filter {
            predicate: Some(json!({"field":"missing","op":"eq","value":""})),
            ..Default::default()
        })
        .is_err()
    );
    Ok(())
}
#[test]
fn offline_reconnect_path_reuse_scope() -> Result<()> {
    let s = Space::new()?;
    let old = s.src.join("photo");
    fs::write(&old, "one")?;
    s.scan()?;
    let id = s.all()?[0].id.clone();
    let gone = s.src.with_file_name("away");
    fs::rename(&s.src, &gone)?;
    assert_eq!(s.scan()?.offline, 1);
    assert!(!s.all()?[0].online);
    assert!(s.c.original(&id).is_err());
    fs::rename(&gone, &s.src)?;
    fs::rename(&old, s.src.join("moved"))?;
    fs::write(&old, "two")?;
    s.scan()?;
    assert_eq!(s.all()?.len(), 2);
    assert!(s.c.original(&id)?.ends_with("moved"));
    assert!(Catalog::open(&s.c.home).is_err());
    assert!(s.c.attach(s.src.parent().unwrap(), false).is_err());
    Ok(())
}
#[test]
#[cfg(unix)]
fn preview_replay_and_split() -> Result<()> {
    let s = Space::new()?;
    fs::write(s.src.join("旅行.jpg"), "data")?;
    s.scan()?;
    let intent = json!({"op":"archive","target":s.target,"by":"kind"});
    let preview = s.c.preview(&intent)?;
    let plan = preview["plan"].as_str().unwrap();
    assert_eq!(fs::read_dir(&s.target)?.count(), 0);
    let receipt = s.c.commit(plan)?;
    assert_eq!(s.c.commit(plan)?, receipt);
    let path = s.target.join("图片/旅行.jpg");
    assert_eq!(fs::read(&path)?, b"data");
    fs::remove_file(&path)?;
    s.scan()?;
    assert_eq!(s.exec(intent.clone())?["count"], 0);
    assert!(!path.exists());
    fs::write(&path, "replacement")?;
    assert_eq!(s.c.reconcile()?[0]["state"], "split");
    fs::write(s.src.join("new.jpg"), "new bytes")?;
    s.scan()?;
    let next = s.c.preview(&intent)?;
    fs::write(s.src.join("new.jpg"), "changed")?;
    assert!(s.c.commit(next["plan"].as_str().unwrap()).is_err());
    assert!(!s.target.join("图片/new.jpg").exists());
    assert_eq!(fs::read(path)?, b"replacement");
    Ok(())
}
#[test]
fn cancelled_scan_preserves_last_snapshot() -> Result<()> {
    let s = Space::new()?;
    fs::write(s.src.join("file"), "1")?;
    s.scan()?;
    let rev = s.c.revision()?;
    assert!(s.c.scan(|_| anyhow::bail!("CANCELLED")).is_err());
    assert_eq!(s.c.revision()?, rev);
    assert_eq!(s.c.jobs()?[0]["state"], "cancelled");
    Ok(())
}

#[test]
fn overlapping_backup_protects_aliases_before_scan_and_after_disable() -> Result<()> {
    let s = Space::new()?;
    let backup = s.src.join("z备份");
    let similar = s.src.join("z备份副本");
    fs::create_dir(&backup)?;
    fs::create_dir(&similar)?;
    let primary = s.src.join("a.txt");
    fs::write(&primary, "copy")?;
    fs::hard_link(&primary, backup.join("alias.txt"))?;
    fs::write(similar.join("b.txt"), "copy")?;
    fs::write(similar.join("key.PFSKEY"), "excluded")?;
    s.scan()?;
    let check = |protected| -> Result<()> {
        let page = s.c.query(
            &Filter {
                root: Some(s.root.clone()),
                ..Default::default()
            },
            None,
            20,
        )?;
        assert_eq!(page.items.len(), 2);
        for item in page.items {
            assert_eq!(item.protected, protected && item.known == 2);
        }
        assert_eq!(s.c.duplicates(None)?.protected, u64::from(protected));
        Ok(())
    };
    check(false)?;
    let id = s.c.attach(&backup, true)?;
    check(true)?;
    s.c.disable(&id)?;
    s.scan()?;
    check(true)?;
    Ok(())
}
