#![cfg(all(feature = "vault", feature = "catalog"))]

use anyhow::Result;
use pfs_core::{
    Catalog, digest, private_dir,
    vault::{
        Vault,
        offline::{
            MAX_BUNDLE_BYTES, MAX_BUNDLE_MANIFEST, MAX_OFFLINE_READ, OfflineSession, verify_bundle,
        },
        online::{ONLINE_PIN_SCHEMA, OnlinePin, OnlineSession, validate_catalog_bounds},
    },
};
use std::fs;

#[test]
fn trusted_online_point_reads_only_authenticated_required_blocks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = private_dir(&temp.path().join("private"))?;
    let source = private_dir(&root.join("source"))?;
    let repository = private_dir(&root.join("vault"))?;
    let key_path = root.join("recovery.pfskey");
    let other_key = root.join("wrong.pfskey");
    let other = private_dir(&root.join("wrong-vault"))?;
    Vault::init(&other, &other_key)?;
    let wrong = zeroize::Zeroizing::new(fs::read(other_key)?);
    let data: Vec<u8> = (0..(6 * 65_536 + 16)).map(|i| (i % 251) as u8).collect();
    fs::write(source.join("video.mp4"), &data)?;
    fs::hard_link(source.join("video.mp4"), source.join("linked.mp4"))?;
    let catalog = Catalog::open(&root.join("catalog"))?;
    let source_id = catalog.attach(&source, false)?;
    catalog.scan(|_| Ok(()))?;
    let vault = Vault::init(&repository, &key_path)?;
    let key = zeroize::Zeroizing::new(fs::read(key_path)?);
    let receipt = catalog.capture(&source_id, &vault)?;
    let point = receipt["point"].as_str().unwrap();
    let header = fs::read(repository.join("vault.meta.json"))?;
    let mut manifest = fs::read(repository.join(format!("points/{point}.bin")))?;
    let plan = vault.inspect(point)?;
    validate_catalog_bounds(&plan, manifest.len() as u64)?;
    assert!(validate_catalog_bounds(&plan, MAX_BUNDLE_MANIFEST + 1).is_err());
    let mut pin = OnlinePin {
        schema: ONLINE_PIN_SCHEMA,
        plugin: "s3".into(),
        endpoint: "https://example.org/bucket/vault/".into(),
        region: "us-east-1".into(),
        point: point.into(),
        header: digest(&header),
        manifest: digest(&manifest),
    };
    let encoded = serde_json::to_vec(&pin)?;
    let incorrect_code = "0".repeat(64);
    assert_eq!(
        OnlinePin::from_trust_code(&encoded, &incorrect_code)
            .unwrap_err()
            .to_string(),
        "ONLINE_PIN_MISMATCH"
    );
    pin = OnlinePin::from_trust_code(&encoded, &digest(&encoded))?;
    assert!(!encoded.windows(key.len()).any(|w| w == &key[..]));
    let fail_open = |pin: &OnlinePin, manifest: &[u8], key: &[u8]| match OnlineSession::open(
        pin, &header, manifest, key,
    ) {
        Ok(_) => panic!("accepted invalid open"),
        Err(e) => e.to_string(),
    };
    assert_eq!(fail_open(&pin, &manifest, &wrong), "WRONG_RECOVERY_KEY");
    let reader = OnlineSession::open(&pin, &header, &manifest, &key)?;
    assert_eq!(reader.summary()["assets"], 1);
    let page = reader.page("MP4", Some("视频"), 0, 1)?;
    assert_eq!(page["next"], 1); // Two paths reference one source asset.
    let asset = page["items"][0]["asset"].as_str().unwrap();
    assert!(!page["items"][0]["cached"].as_bool().unwrap());
    let object = reader.object(asset)?;
    let cipher = fs::read(repository.join(format!("objects/{}.bin", object.generation)))?;
    let offset = 2 * 65_536 - 7;
    let len = 30;
    let mut calls = vec![];
    let content = reader.read(asset, offset, len, |_, pos, out| {
        calls.push((pos, out.len()));
        out.copy_from_slice(&cipher[pos as usize..pos as usize + out.len()]);
        Ok(())
    })?;
    assert_eq!(content, data[offset as usize..offset as usize + len]);
    assert_eq!(calls, [(0, 32), (32 + 65_552, 2 * 65_552)]);
    let descriptor = reader.offline_descriptor(asset)?;
    assert!(reader.offline_descriptor("unlisted-asset").is_err());
    let code = digest(&descriptor);
    let bundle = root.join("from-online.pfsbundle");
    fs::write(&bundle, [&descriptor[..], &cipher].concat())?;
    verify_bundle(&bundle, &code, || Ok(()))?;
    let offline = OfflineSession::open(&bundle, &code, &key)?;
    assert_eq!(offline.read(asset, offset, len)?, content);
    let exported = root.join("from-local.pfsbundle");
    let report =
        vault.export_offline(point, &exported, &[asset.into()], false, MAX_BUNDLE_BYTES)?;
    assert_eq!(report["trust_code"], code);
    assert_eq!(fs::read(&bundle)?, fs::read(&exported)?);
    assert!(
        reader
            .read(asset, 0, MAX_OFFLINE_READ + 1, |_, _, _| unreachable!())
            .is_err()
    );
    assert_eq!(
        reader.read_whole(asset, offset, len, cipher.len() as u64, &cipher)?,
        content
    );
    assert_eq!(
        reader
            .read_whole(asset, offset, len, cipher.len() as u64 - 1, &cipher)
            .unwrap_err()
            .to_string(),
        "WHOLE_OBJECT_LIMIT"
    );
    let mut corrupt = cipher;
    // A later unrequested block cannot affect a successful range, but the
    // full-object path must reject the bad ciphertext digest.
    *corrupt.last_mut().unwrap() ^= 1;
    fs::write(&bundle, [&descriptor[..], &corrupt].concat())?;
    assert_eq!(
        verify_bundle(&bundle, &code, || Ok(()))
            .unwrap_err()
            .to_string(),
        "INTEGRITY_FAILED"
    );
    assert_eq!(
        reader
            .read_whole(asset, 0, 1, corrupt.len() as u64, &corrupt)
            .unwrap_err()
            .to_string(),
        "INTEGRITY_FAILED"
    );
    let before = reader.read(asset, 0, 1, |_, pos, out| {
        out.copy_from_slice(&corrupt[pos as usize..pos as usize + out.len()]);
        Ok(())
    })?;
    assert_eq!(before, &data[..1]);
    assert_eq!(
        reader
            .read(asset, (data.len() - 1) as u64, 1, |_, pos, out| {
                out.copy_from_slice(&corrupt[pos as usize..pos as usize + out.len()]);
                Ok(())
            })
            .unwrap_err()
            .to_string(),
        "INTEGRITY_FAILED"
    );
    *manifest.last_mut().unwrap() ^= 1;
    assert_eq!(fail_open(&pin, &manifest, &key), "ONLINE_PIN_CHANGED");
    pin.manifest = digest(&manifest);
    assert_eq!(fail_open(&pin, &manifest, &key), "MANIFEST_AUTH_FAILED");
    Ok(())
}
