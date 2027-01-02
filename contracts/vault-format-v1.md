# PFS Encrypted Vault Format v1

## Key Derivation

1. UTF-8 passphrase + UTF-8 optional second passphrase (`salt2`; empty uses rclone crypt default salt `a80df43a8fbd0308a7cab83e581f86b1`).
2. `scrypt(password, salt, N=16384, r=8, p=1, dkLen=80)`:
   - bytes `0..32`: `rclone_data_key` (32B) — used for object bodies (exact `rclone crypt` interop).
   - bytes `32..64`: `rclone_name_key` (32B)
   - bytes `64..80`: `rclone_name_tweak` (16B)
3. Domain-separated subkeys via `HKDF-SHA256(ikm = scrypt_output, salt = vault_id.as_bytes())`:
   - `info = "pfs/v1/blob-id-key"` -> `K_id` (32B)
   - `info = "pfs/v1/metadata-key"` -> `K_meta` (32B)
   - `info = "pfs/v1/local-catalog-key"` -> `K_local` (32B)

## Object Body Format (`rclone crypt` compatible)

- Header (32 bytes): magic `RCLONE\x00\x00` (8B) + random `nonce0` (24B).
- Block size: `65536` bytes plaintext -> `65552` bytes ciphertext (`XSalsa20-Poly1305`, 16B Poly1305 tag prepended per block: `tag[16] || ciphertext`, matching `rclone crypt` / NaCl `secretbox` / `libsodium` `crypto_secretbox_easy`).
- Block `i` nonce: little-endian increment of `nonce0` by `i` with carry across all 24 bytes.
- Block `i` offset in ciphertext: `32 + i * 65552`.
- Exact ciphertext size for plaintext length `L`: `32 + L + 16 * ceil(L / 65536)` (empty file = `32` bytes).

## Content Identity (`blob_id`)

- `blob_id = hex_lower(HMAC-SHA256(K_id, SHA256(plaintext_bytes)))` (64 lowercase hex chars).
- Same plaintext in two different vaults (`vault_id`) yields different `blob_id`.

## Metadata / Event / Manifest Envelope

- Cipher: `XChaCha20-Poly1305` (16B tag appended to ciphertext) with random 24-byte nonce prepended.
- AAD: `u64 BE` length-prefixed encoding (`concat(u64_be(len(p)) || p)`) of `(format_version: u32 BE, vault_id, object_type, object_id)` (per `core/model/src/canonical.rs`).
- Format: `b"PFSMETA1"` (8B) + `nonce` (24B) + `ciphertext_and_tag`.
