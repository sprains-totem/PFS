//! Cross-platform secret storage (`SecretStore` trait).
//!
//! Includes a pure-Rust encrypted local file store (`FileEncryptedSecretStore`, XChaCha20-Poly1305)
//! for headless Linux/CI/worker environments plus native OS adapters:
//! - Linux: `secret-tool` (Freedesktop Secret Service)
//! - macOS: `security` (Keychain Services)
//! - Windows: `CredWriteW` / `CredReadW` / `CredDeleteW` (Credential Manager)

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use pfs_model::{ErrorCode, PfsError, PfsResult};
use rand::RngCore;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub trait SecretStore: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn set(&self, key: &str, value: &str) -> PfsResult<()>;
    fn get(&self, key: &str) -> PfsResult<Option<String>>;
    fn delete(&self, key: &str) -> PfsResult<()>;
}

/// Encrypted local JSON secret store using HKDF-SHA256 + XChaCha20-Poly1305.
pub struct FileEncryptedSecretStore {
    path: PathBuf,
    key: [u8; 32],
}

impl FileEncryptedSecretStore {
    pub fn new(path: PathBuf, master_secret: &str) -> Self {
        let hk = Hkdf::<Sha256>::new(Some(b"pfs-platform-secret-store-v1"), master_secret.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(b"secret-store-aead-key", &mut key)
            .expect("valid HKDF length");
        Self { path, key }
    }

    fn load_map(&self) -> PfsResult<BTreeMap<String, String>> {
        if !self.path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&self.path)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Check secret store permissions."))?;
        serde_json::from_str(&raw)
            .map_err(|e| PfsError::new(ErrorCode::IntegrityFailed, e.to_string(), "Secret store JSON corrupted."))
    }

    fn save_map(&self, map: &BTreeMap<String, String>) -> PfsResult<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Check parent dir."))?;
        }
        let body = serde_json::to_string_pretty(map)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))?;
        fs::write(&self.path, body)
            .map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Check write permission."))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

impl SecretStore for FileEncryptedSecretStore {
    fn backend_name(&self) -> &'static str {
        "file-encrypted-xchacha20"
    }

    fn set(&self, key: &str, value: &str) -> PfsResult<()> {
        let mut map = self.load_map()?;
        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let mut nonce = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut nonce);
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: value.as_bytes(),
                    aad: key.as_bytes(),
                },
            )
            .map_err(|_| PfsError::internal("secret encryption failed"))?;
        let mut combined = Vec::with_capacity(24 + ct.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&ct);
        map.insert(key.to_string(), hex::encode(combined));
        self.save_map(&map)
    }

    fn get(&self, key: &str) -> PfsResult<Option<String>> {
        let map = self.load_map()?;
        let Some(hex_ct) = map.get(key) else {
            return Ok(None);
        };
        let combined = hex::decode(hex_ct)
            .map_err(|_| PfsError::integrity("corrupted secret store hex encoding"))?;
        if combined.len() < 24 + 16 {
            return Err(PfsError::integrity("truncated secret store ciphertext"));
        }
        let (nonce, ct) = combined.split_at(24);
        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let pt = cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: key.as_bytes(),
                },
            )
            .map_err(|_| PfsError::integrity("secret decryption failed (wrong master key or tampered entry)"))?;
        String::from_utf8(pt)
            .map(Some)
            .map_err(|_| PfsError::integrity("decrypted secret is not valid UTF-8"))
    }

    fn delete(&self, key: &str) -> PfsResult<()> {
        let mut map = self.load_map()?;
        if map.remove(key).is_some() {
            self.save_map(&map)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub struct WindowsCredManStore;

#[cfg(target_os = "windows")]
impl SecretStore for WindowsCredManStore {
    fn backend_name(&self) -> &'static str {
        "win32-credman"
    }
    fn set(&self, key: &str, value: &str) -> PfsResult<()> {
        crate::windows::credman_set(&format!("pfs:{}", key), value)
    }
    fn get(&self, key: &str) -> PfsResult<Option<String>> {
        crate::windows::credman_get(&format!("pfs:{}", key))
    }
    fn delete(&self, key: &str) -> PfsResult<()> {
        crate::windows::credman_delete(&format!("pfs:{}", key))
    }
}

#[cfg(target_os = "macos")]
pub struct MacOsKeychainStore;

#[cfg(target_os = "macos")]
impl SecretStore for MacOsKeychainStore {
    fn backend_name(&self) -> &'static str {
        "macos-keychain"
    }
    fn set(&self, key: &str, value: &str) -> PfsResult<()> {
        use std::process::Command;
        let status = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                "io.sprains-totem.pfs",
                "-a",
                key,
                "-w",
                value,
            ])
            .status()
            .map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Unlock macOS Keychain."))?;
        if !status.success() {
            return Err(PfsError::new(ErrorCode::PermissionRequired, "security add-generic-password failed", "Unlock Keychain."));
        }
        Ok(())
    }
    fn get(&self, key: &str) -> PfsResult<Option<String>> {
        use std::process::Command;
        let out = Command::new("security")
            .args(["find-generic-password", "-s", "io.sprains-totem.pfs", "-a", key, "-w"])
            .output()
            .map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Unlock macOS Keychain."))?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim_end().to_string()))
    }
    fn delete(&self, key: &str) -> PfsResult<()> {
        use std::process::Command;
        let _ = Command::new("security")
            .args(["delete-generic-password", "-s", "io.sprains-totem.pfs", "-a", key])
            .status();
        Ok(())
    }
}

/// Construct the default platform `SecretStore` using an encrypted file fallback when needed.
pub fn default_secret_store(fallback_path: PathBuf, master_secret: &str) -> Box<dyn SecretStore> {
    #[cfg(target_os = "windows")]
    {
        let _ = (fallback_path, master_secret);
        Box::new(WindowsCredManStore)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (fallback_path, master_secret);
        Box::new(MacOsKeychainStore)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(FileEncryptedSecretStore::new(fallback_path, master_secret))
    }
}
