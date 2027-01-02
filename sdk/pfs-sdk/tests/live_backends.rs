//! Live integration tests against real S3 (e.g. MinIO) and real WebDAV servers.
//!
//! Marked `#[ignore]` so offline `cargo test --workspace` stays fast and deterministic.
//! Run against real services with:
//! ```text
//! PFS_LIVE_S3_ENDPOINT=http://127.0.0.1:9000 \
//! PFS_LIVE_S3_BUCKET=pfs-live-test \
//! PFS_LIVE_S3_ACCESS_KEY=minioadmin \
//! PFS_LIVE_S3_SECRET_KEY=minioadmin \
//!   cargo test -p pfs-sdk --test live_backends live_s3 -- --ignored --nocapture
//!
//! PFS_LIVE_WEBDAV_URL=http://127.0.0.1:8088/ \
//! PFS_LIVE_WEBDAV_USER=pfsuser \
//! PFS_LIVE_WEBDAV_PASS=pfspass \
//!   cargo test -p pfs-sdk --test live_backends live_webdav -- --ignored --nocapture
//! ```

#![cfg(feature = "vault")]

use pfs_plugin_s3::{S3Config, S3StorageProvider};
use pfs_plugin_webdav::{WebDavConfig, WebDavStorageProvider};
use pfs_storage_contract::{
    CapabilityStatus, CreatePolicy, DeleteOutcome, DeletePrecondition, StorageProvider,
    StorageTarget,
};
use pfs_vault::VaultKeys;
use std::io::Cursor;

fn test_keys() -> VaultKeys {
    VaultKeys::derive("live-vault", "epoch-1", "live-backend-test-pass", Some("pfs-live-salt-01"))
        .expect("derive vault keys")
}

#[test]
#[ignore]
fn live_s3_end_to_end() {
    let endpoint = std::env::var("PFS_LIVE_S3_ENDPOINT").expect("PFS_LIVE_S3_ENDPOINT");
    let bucket = std::env::var("PFS_LIVE_S3_BUCKET").expect("PFS_LIVE_S3_BUCKET");
    let access_key = std::env::var("PFS_LIVE_S3_ACCESS_KEY").expect("PFS_LIVE_S3_ACCESS_KEY");
    let secret_key = std::env::var("PFS_LIVE_S3_SECRET_KEY").expect("PFS_LIVE_S3_SECRET_KEY");
    let region = std::env::var("PFS_LIVE_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    let prefix = format!("live-test-{}", pfs_model::now_ms());

    let provider = S3StorageProvider::new(
        "live-dev".into(),
        "s3-live".into(),
        format!("{endpoint}/{bucket}/{prefix}"),
        1,
        false,
        true,
        S3Config {
            endpoint: endpoint.clone(),
            region,
            bucket,
            prefix,
            path_style: true,
            access_key,
            secret_key,
            session_token: None,
        },
    );

    let scope = "blobs";
    let report = provider.probe(scope, true).expect("s3 probe");
    println!("S3 probe report: {report:#?}");
    assert!(report.safe_for_publish, "S3 must be safe_for_publish");
    assert_eq!(report.range_read, CapabilityStatus::Available, "S3 must support Range");

    // 1. Empty object roundtrip + CreateNewOnly rejection
    let empty_t = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.into(),
        locator: format!("{scope}/empty.bin"),
        expected_version: None,
    };
    let ev_empty = provider
        .upload(&empty_t, &[], CreatePolicy::CreateNewOnly)
        .expect("upload empty");
    assert!(provider.read(&empty_t).expect("read empty").is_empty());
    let overwrite_err = provider.upload(&empty_t, b"nope", CreatePolicy::CreateNewOnly);
    println!("S3 CreateNewOnly overwrite result: {overwrite_err:?}");
    if report.conditional_create == CapabilityStatus::Available {
        assert!(
            overwrite_err.is_err(),
            "CreateNewOnly must reject overwrite when probed Available"
        );
    }

    // 2. Encrypted blob upload + stat + full decrypt + cross-block Range decrypt
    let keys = test_keys();
    let mut plaintext = Vec::with_capacity(200_000);
    for i in 0..200_000u32 {
        plaintext.push(((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8);
    }
    let nonce0 = [0x42u8; 24];
    let ciphertext = keys.encrypt_object_with_nonce(&plaintext, nonce0);

    let blob_t = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.into(),
        locator: format!("{scope}/blob-enc.bin"),
        expected_version: None,
    };
    let ev_blob = provider
        .upload(&blob_t, &ciphertext, CreatePolicy::CreateNewOnly)
        .expect("upload encrypted blob");
    let st = provider
        .stat(&blob_t)
        .expect("stat encrypted blob")
        .expect("must exist");
    assert_eq!(st.size_bytes, ciphertext.len() as u64);

    // Full object readback + decrypt
    let downloaded = provider.read(&blob_t).expect("read encrypted blob");
    assert_eq!(downloaded, ciphertext);
    let decrypted_full = keys
        .decrypt_object(&downloaded, Some(&nonce0))
        .expect("decrypt full object");
    assert_eq!(decrypted_full, plaintext);

    // Cross-block Range read (across 64 KiB boundary)
    let plain_off = 65_000u64;
    let plain_len = 2_048u64;
    let blk_size = 65_536u64;
    let cipher_blk = 65_536u64 + 16;
    let first_blk = plain_off / blk_size;
    let last_blk = (plain_off + plain_len - 1) / blk_size;
    let cipher_start = 32 + first_blk * cipher_blk;
    let cipher_end = (32 + (last_blk + 1) * cipher_blk).min(ciphertext.len() as u64);
    let rr = provider
        .read_range(&blob_t, cipher_start, cipher_end - cipher_start)
        .expect("s3 read_range");
    assert!(rr.is_partial_slice, "S3 range must return partial HTTP 206 slice");
    assert_eq!(rr.bytes.len() as u64, cipher_end - cipher_start);

    // Reconstruct header + aligned slice for VaultKeys::decrypt_range
    let mut full_cipher_check = vec![0u8; ciphertext.len()];
    full_cipher_check[..32].copy_from_slice(&ciphertext[..32]);
    full_cipher_check[cipher_start as usize..cipher_end as usize].copy_from_slice(&rr.bytes);
    let mut cursor = Cursor::new(&full_cipher_check);
    let decrypted_slice = keys
        .decrypt_range(
            &mut cursor,
            ciphertext.len() as u64,
            Some(&nonce0),
            plain_off,
            plain_len,
        )
        .expect("decrypt cross-block range");
    assert_eq!(
        decrypted_slice,
        &plaintext[plain_off as usize..(plain_off + plain_len) as usize]
    );

    // 3. List pagination
    let p1 = provider.list_page(scope, None, 1).expect("list_page 1");
    assert_eq!(p1.items.len(), 1);
    assert!(p1.truncated, "list_page(limit=1) with >=2 objects must be truncated");
    let p2 = provider
        .list_page(scope, p1.next_cursor.as_deref(), 10)
        .expect("list_page 2");
    assert!(!p2.items.is_empty());

    // 4. Real S3 multipart upload (part 1 >= 5 MiB per S3 spec!)
    let mp_t = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.into(),
        locator: format!("{scope}/mp-5m.bin"),
        expected_version: None,
    };
    let part1_bytes = vec![0xAAu8; 5 * 1024 * 1024];
    let part2_bytes = b"tail-part-2-bytes".to_vec();
    let sess = provider.start_upload(&mp_t).expect("start_upload");
    let c1 = provider.write_part(&sess, 1, &part1_bytes).expect("write_part 1");
    let prog1 = provider.resume_upload(&sess).expect("resume_upload 1");
    assert_eq!(prog1.contiguous_bytes, part1_bytes.len() as u64);
    let c2 = provider.write_part(&sess, 2, &part2_bytes).expect("write_part 2");
    let ev_mp = provider.finish_upload(&sess, &[c1, c2]).expect("finish_upload");
    let mp_stat = provider.stat(&mp_t).expect("stat mp").expect("mp exists");
    assert_eq!(mp_stat.size_bytes, (part1_bytes.len() + part2_bytes.len()) as u64);

    // 5. Cleanup via exact delete when supported (or print why skipped)
    if report.safe_for_gc {
        for (t, ev, req_id) in [
            (&empty_t, &ev_empty, "live-del-empty"),
            (&blob_t, &ev_blob, "live-del-blob"),
            (&mp_t, &ev_mp, "live-del-mp"),
        ] {
            let vid = ev.version_id.clone().expect("version_id for safe_for_gc");
            let out = provider
                .delete_exact(
                    t,
                    &DeletePrecondition {
                        expected_version: vid,
                        expected_etag: ev.etag.clone(),
                        allow_weak_etag: false,
                    },
                    req_id,
                )
                .expect("delete_exact");
            assert!(
                matches!(out, DeleteOutcome::Completed { .. }),
                "unexpected delete outcome: {out:?}"
            );
        }
    } else {
        println!(
            "S3 bucket versioning/safe_for_gc not active (warnings={:?}); skipping delete_exact assertion",
            report.warnings
        );
    }

    println!("LIVE_S3_E2E_PASS");
}

#[test]
#[ignore]
fn live_webdav_end_to_end() {
    let base_url = std::env::var("PFS_LIVE_WEBDAV_URL").expect("PFS_LIVE_WEBDAV_URL");
    let username = std::env::var("PFS_LIVE_WEBDAV_USER").ok();
    let password = std::env::var("PFS_LIVE_WEBDAV_PASS").ok();

    let provider = WebDavStorageProvider::new(
        "live-dev".into(),
        "webdav-live".into(),
        base_url.clone(),
        1,
        false,
        true,
        WebDavConfig {
            base_url,
            username,
            password,
            bearer_token: None,
        },
    );

    let scope = format!("live-dav-{}", pfs_model::now_ms());
    let report = provider.probe(&scope, true).expect("webdav probe");
    println!("WebDAV probe report: {report:#?}");
    assert!(report.safe_for_publish, "WebDAV must be safe_for_publish");

    // 1. Empty object + CreateNewOnly
    let empty_t = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.clone(),
        locator: format!("{scope}/empty.bin"),
        expected_version: None,
    };
    let ev_empty = provider
        .upload(&empty_t, &[], CreatePolicy::CreateNewOnly)
        .expect("dav upload empty");
    assert!(provider.read(&empty_t).expect("dav read empty").is_empty());

    // 2. Encrypted object upload + readback + decrypt + Range check
    let keys = test_keys();
    let plaintext = b"webdav-live-encrypted-payload-0123456789abcdef".repeat(200);
    let nonce0 = [0x24u8; 24];
    let ciphertext = keys.encrypt_object_with_nonce(&plaintext, nonce0);
    let blob_t = StorageTarget {
        instance_id: provider.instance_id().into(),
        scope: scope.clone(),
        locator: format!("{scope}/blob space %.bin"),
        expected_version: None,
    };
    let ev_blob = provider
        .upload(&blob_t, &ciphertext, CreatePolicy::CreateNewOnly)
        .expect("dav upload encrypted blob with spaces/%");
    let read_back = provider.read(&blob_t).expect("dav read encrypted blob");
    assert_eq!(read_back, ciphertext);
    assert_eq!(
        keys.decrypt_object(&read_back, Some(&nonce0)).expect("dav decrypt"),
        plaintext
    );

    let rr = provider.read_range(&blob_t, 10, 16).expect("dav read_range");
    if report.range_read == CapabilityStatus::Available {
        assert!(rr.is_partial_slice);
        assert_eq!(rr.bytes, &ciphertext[10..26]);
    } else {
        println!(
            "WebDAV range_read status={:?}, is_partial={}",
            report.range_read, rr.is_partial_slice
        );
    }

    // 3. PROPFIND list_page pagination
    let p1 = provider.list_page(&scope, None, 1).expect("dav list_page 1");
    assert_eq!(p1.items.len(), 1);
    assert!(p1.truncated);
    let p2 = provider
        .list_page(&scope, p1.next_cursor.as_deref(), 10)
        .expect("dav list_page 2");
    assert!(!p2.items.is_empty());

    // 4. Cleanup exact delete if safe_for_gc
    if report.safe_for_gc {
        for (t, ev, req_id) in [
            (&empty_t, &ev_empty, "dav-del-empty"),
            (&blob_t, &ev_blob, "dav-del-blob"),
        ] {
            let vid = ev.version_id.clone().expect("version_id");
            let out = provider
                .delete_exact(
                    t,
                    &DeletePrecondition {
                        expected_version: vid,
                        expected_etag: ev.etag.clone(),
                        allow_weak_etag: false,
                    },
                    req_id,
                )
                .expect("dav delete_exact");
            assert!(
                matches!(out, DeleteOutcome::Completed { .. }),
                "unexpected dav delete outcome: {out:?}"
            );
        }
    } else {
        println!(
            "WebDAV safe_for_gc=false (warnings={:?}); skipping delete_exact",
            report.warnings
        );
    }

    println!("LIVE_WEBDAV_E2E_PASS");
}
