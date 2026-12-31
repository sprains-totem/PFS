#![cfg(all(feature = "vault", feature = "catalog"))]
use anyhow::Result;
use pfs_core::{vault::Vault, *};
use std::fs;

#[test]
fn capture_boundaries_dedup_range_and_damage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = private_dir(&tmp.path().join("private"))?;
    let source = private_dir(&home.join("src"))?;
    let dest = private_dir(&home.join("backup"))?;
    let key = home.join("key");
    let data: Vec<u8> = (0..200_001).map(|i| (i % 251) as u8).collect();
    for n in [0, 1, 65535, 65536, 65537, 200001] {
        fs::write(source.join(format!("item-{n}")), &data[..n])?;
    }
    fs::hard_link(source.join("item-1"), source.join("link"))?;
    fs::copy(source.join("item-1"), source.join("copy"))?;
    let c = Catalog::open(&home.join("home"))?;
    let root = c.attach(&source, false)?;
    c.scan(|_| Ok(()))?;
    let vault = Vault::init(&dest, &key)?;
    let report = c.capture(&root, &vault)?;
    let point = report["point"].as_str().unwrap();
    let p = vault.inspect(point)?;
    assert_eq!(p.entries.len(), 7);
    assert_eq!(p.objects.len(), 6);
    for obj in p.objects.values() {
        for (off, n) in [
            (0, 0),
            (0, 32),
            (65535, 3),
            (65536, 70000),
            (199999, 3000),
            (u64::MAX, 3),
        ] {
            let result = vault.read_at(obj, off, n)?;
            let start = off.min(obj.size) as usize;
            assert_eq!(result, data[start..(start + n).min(obj.size as usize)]);
        }
        assert_eq!(
            obj.cipher_size,
            32 + obj.size + 16 * obj.size.div_ceil(65536)
        );
    }
    let out = private_dir(&home.join("out"))?;
    #[cfg(windows)]
    {
        assert_eq!(
            vault.restore(point, &out, false).unwrap_err().to_string(),
            "EXPAND_LINKS_REQUIRED"
        );
        assert_eq!(fs::read_dir(&out)?.count(), 0);
    }
    vault.restore(point, &out, cfg!(windows))?;
    let f = out.join("files");
    let original = Stamp::at(&f.join("item-1"))?.key;
    assert_eq!(Stamp::at(&f.join("link"))?.key == original, cfg!(unix));
    assert_ne!(Stamp::at(&f.join("copy"))?.key, original);
    assert_eq!(fs::read(f.join("link"))?, data[..1]);
    assert!(vault.restore(point, &out, false).is_err());
    fs::write(f.join("link"), "new")?;
    fs::write(source.join("item-1"), "second")?;
    assert!(c.capture(&root, &vault).is_err());
    c.scan(|_| Ok(()))?;
    let next = c.capture(&root, &vault)?;
    let next = vault.inspect(next["point"].as_str().unwrap())?;
    assert_eq!(next.parent.as_deref(), Some(point));
    assert_eq!(fs::read_dir(dest.join("objects"))?.count(), 7);
    assert_eq!(vault.verify(point)?["verified"], true);
    let obj = p.objects.values().find(|v| v.size == 200001).unwrap();
    let path = dest.join("objects").join(format!("{}.bin", obj.generation));
    let mut cipher = fs::read(&path)?;
    cipher[48] ^= 1;
    fs::write(&path, &cipher)?;
    assert!(vault.read_at(obj, 0, 1).is_err());
    assert_eq!(vault.verify(point)?["verified"], false);
    fs::write(&path, &cipher[..100])?;
    assert!(vault.read_at(obj, 0, 1).is_err());
    fs::remove_file(path)?;
    let empty = private_dir(&home.join("empty"))?;
    assert!(vault.restore(point, &empty, false).is_err());
    assert_eq!(fs::read_dir(empty)?.count(), 0);
    let manifest = dest.join("points").join(format!("{point}.bin"));
    let mut bytes = fs::read(&manifest)?;
    bytes[4] ^= 1;
    fs::write(&manifest, &bytes)?;
    assert!(vault.inspect(point).is_err());
    Ok(())
}
#[test]
fn separate_vaults_and_immutable_metadata() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = private_dir(&temp.path().join("private"))?;
    let src = private_dir(&home.join("src"))?;
    let c = Catalog::open(&home.join("home"))?;
    fs::write(src.join("original"), "content")?;
    let r = c.attach(&src, false)?;
    c.scan(|_| Ok(()))?;
    let mut ids = vec![];
    for i in 0..2 {
        let dest = private_dir(&home.join(format!("v{i}")))?;
        let key = home.join(format!("k{i}"));
        let v = Vault::init(&dest, &key)?;
        let result = c.capture(&r, &v)?;
        let p = v.inspect(result["point"].as_str().unwrap())?;
        ids.push(p.objects.keys().next().unwrap().clone());
        let filename = dest.join("points").join(format!("{}.bin", p.id));
        let fake = id();
        fs::copy(filename, dest.join("points").join(format!("{fake}.bin")))?;
        assert!(v.inspect(&fake).is_err());
        assert!(!fs::read_to_string(dest.join("vault.meta.json"))?.contains("original"));
    }
    assert_ne!(ids[0], ids[1]);
    Ok(())
}
