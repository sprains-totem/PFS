#![cfg(all(feature = "vault", feature = "catalog"))]

use anyhow::Result;
use pfs_core::{
    Catalog, digest, private_dir,
    vault::{
        Vault,
        offline::{MAX_BUNDLE_BYTES, MAX_OFFLINE_READ, OfflineSession, verify_bundle},
    },
};
use std::fs;

#[test]
fn detached_code_binds_point_and_selection_and_import_checks_every_object() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let base = private_dir(&dir.path().join("private"))?;
    let source = private_dir(&base.join("source"))?;
    let repository = private_dir(&base.join("vault"))?;
    let key = base.join("test.pfskey");
    let full = base.join("all.pfsbundle");
    let subset = base.join("some.pfsbundle");
    let only_index = base.join("index.pfsbundle");
    let corrupted = base.join("damaged.pfsbundle");
    let data: Vec<_> = (0..196_611).map(|i| (i % 251) as u8).collect();
    fs::write(source.join("video.mp4"), &data)?;
    fs::hard_link(source.join("video.mp4"), source.join("linked.mp4"))?;
    fs::copy(source.join("video.mp4"), source.join("copy.mp4"))?;
    fs::write(source.join("missing.txt"), b"MUST NOT APPEAR AS PLAINTEXT")?;
    let catalog = Catalog::open(&base.join("catalog"))?;
    let root = catalog.attach(&source, false)?;
    catalog.scan(|_| Ok(()))?;
    let v = Vault::init(&repository, &key)?;
    let result = catalog.capture(&root, &v)?;
    let point = result["point"].as_str().unwrap();
    let p = v.inspect(point)?;
    let find = |name| {
        p.entries
            .iter()
            .find(|e| e.paths.iter().any(|path| path.ends_with(name)))
            .unwrap()
    };
    let video = find("video.mp4");
    let copy = find("copy.mp4");
    let missing = find("missing.txt");

    let export = |output, assets: &[String], metadata_only| {
        v.export_offline(point, output, assets, metadata_only, MAX_BUNDLE_BYTES)
    };
    let a = export(&full, &[], false)?;
    let b = export(&subset, std::slice::from_ref(&video.asset), false)?;
    let c = export(&only_index, &[], true)?;
    let ac = a["trust_code"].as_str().unwrap();
    let bc = b["trust_code"].as_str().unwrap();
    let cc = c["trust_code"].as_str().unwrap();
    assert_ne!(ac, bc);
    assert_ne!(bc, cc);
    assert_eq!(a["objects"], 2);
    assert_eq!(b["available_assets"], 2); // Unique ciphertext also supplies the copy.
    assert_eq!(c["objects"], 0);
    assert_eq!(b["bytes"].as_u64().unwrap(), fs::metadata(&subset)?.len());
    assert!(export(&full, &[], false).is_err());
    assert!(v.export_offline(point, &corrupted, &[], false, 60).is_err());
    assert!(!corrupted.exists());
    assert_eq!(
        verify_bundle(&subset, ac, || Ok(()))
            .unwrap_err()
            .to_string(),
        "OFFLINE_CODE_MISMATCH"
    );
    assert_eq!(
        verify_bundle(&full, ac, || anyhow::bail!("CANCELLED"))
            .unwrap_err()
            .to_string(),
        "CANCELLED"
    );
    verify_bundle(&full, ac, || Ok(()))?;
    verify_bundle(&subset, bc, || Ok(()))?;
    verify_bundle(&only_index, cc, || Ok(()))?;
    let material = zeroize::Zeroizing::new(fs::read(&key)?);
    let s = OfflineSession::open(&subset, bc, &material)?;
    assert_eq!(s.summary()["available_assets"], 2);
    let page = s.page("MP4", Some("视频"), 0, 1)?;
    assert_eq!(page["next"], 1);
    assert_eq!(page["items"][0]["cached"], true);
    assert_eq!(s.page("", None, 2, 2)?["next"], serde_json::Value::Null);
    assert_eq!(s.page("missing", None, 0, 5)?["items"][0]["cached"], false);
    assert!(s.read(&video.asset, 0, MAX_OFFLINE_READ + 1).is_err());
    assert_eq!(s.read(&video.asset, 65_531, 20)?, data[65_531..65_551]);
    assert_eq!(s.read(&copy.asset, 196_608, 100)?, data[196_608..]);
    assert!(s.read(&video.asset, 196_611, 1)?.is_empty());
    assert_eq!(
        s.read(&missing.asset, 0, 1).unwrap_err().to_string(),
        "OFFLINE_CONTENT_MISSING"
    );

    let mut blob = fs::read(&subset)?;
    assert!(
        !blob
            .windows(b"missing.txt".len())
            .any(|x| x == b"missing.txt")
    );
    assert!(!blob.windows(material.len()).any(|x| x == &material[..]));
    let descriptor_len = blob.len() - (data.len() + 4 * 16 + 32);
    assert_eq!(digest(&blob[..descriptor_len]), bc);
    // Flip a block right at the end. Descriptor verification alone cannot accept it.
    *blob.last_mut().unwrap() ^= 1;
    fs::write(&corrupted, &blob)?;
    assert_eq!(
        verify_bundle(&corrupted, bc, || Ok(()))
            .unwrap_err()
            .to_string(),
        "INTEGRITY_FAILED"
    );
    let damaged = OfflineSession::open(&corrupted, bc, &material)?;
    assert_eq!(
        damaged
            .read(&video.asset, 196_607, 4)
            .unwrap_err()
            .to_string(),
        "INTEGRITY_FAILED"
    );
    blob.truncate(blob.len() - 1);
    fs::write(&corrupted, &blob)?;
    assert!(verify_bundle(&corrupted, bc, || Ok(())).is_err());
    assert!(damaged.read(&video.asset, 0, 1).is_err());
    fs::write(&subset, &blob)?;
    assert!(s.read(&video.asset, 0, 1).is_err()); // Previously opened session refuses replaced bytes.
    Ok(())
}
