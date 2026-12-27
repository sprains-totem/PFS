#![cfg(feature = "vault")]
use pfs_core::{
    digest,
    vault::{Object, Vault},
};
use std::{fs, path::PathBuf};

#[test]
#[ignore = "Run scripts/interop.py with an independent rclone binary"]
fn rclone_vectors() -> anyhow::Result<()> {
    let base = PathBuf::from(std::env::var("PFS_VECTOR_DIR")?);
    let v = Vault::open(&base.join("vault"), &base.join("test.pfskey"))?;
    for size in [0, 1, 65535, 65536, 65537, 198765] {
        let original = fs::read(base.join("input").join(size.to_string()))?;
        let data = fs::read(base.join(format!("vault/objects/fixture-{size}.bin")))?;
        let generation = pfs_core::id();
        fs::write(base.join(format!("vault/objects/{generation}.bin")), &data)?;
        let obj = Object {
            generation,
            nonce: data[8..32].try_into()?,
            size,
            sha256: digest(&original),
            cipher_size: data.len() as u64,
            cipher_sha256: digest(&data),
            blob_id: String::new(),
        };
        assert_eq!(v.read_at(&obj, 0, original.len())?, original);
    }
    Ok(())
}
