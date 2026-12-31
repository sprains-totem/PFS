//! Transfer only the opaque preview package. A successful transfer never votes
//! on the authority, ordering or freshness of journal events.
use super::*;
use crate::transfer::{already_exists, download, exists, hash_path};
use pfs_core::{Stamp, private_dir, sync_format};

const PREFIX: &str = "sync-v1/";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    format: u32,
    plugin_api: u32,
    scope: String,
    package: String,
}

fn readback(store: &dyn Store, key: &str, package: &str) -> Result<tempfile::NamedTempFile> {
    let file = download(store, key, sync_format::MAX_PACKAGE)?;
    let m = file.as_file().metadata()?;
    sync_format::check_envelope(File::open(file.path())?, m.len())?;
    ensure!(
        hash_path(file.path())? == package,
        "SYNC_PACKAGE_DIGEST_MISMATCH"
    );
    Ok(file)
}

fn fix_ticket(path: &Path, expected: &Ticket) -> Result<()> {
    if !path.try_exists()? {
        let wrote = publish(path, |f| Ok(serde_json::to_writer(f, expected)?));
        if !already_exists(&wrote) {
            wrote?;
        }
    }
    let stamp = Stamp::at(path)?;
    ensure!(stamp.size <= 4096, "INVALID_SYNC_TRANSFER");
    let mut file = stamp.open(path)?;
    let actual: Ticket = serde_json::from_reader((&mut file).take(stamp.size + 1))?;
    stamp.check(path, &file)?;
    ensure!(actual == *expected, "TRANSFER_BINDING_CHANGED");
    Ok(())
}

impl Session {
    /// Actual destination scope, including the identity of a local root.
    pub fn sync_destination_scope(&self, private_state: &Path) -> Result<String> {
        let private_state = private_state.canonicalize()?;
        ensure!(
            !self.store.location().contains_path(&private_state),
            "TRANSFER_STATE_MUST_BE_SEPARATE"
        );
        self.store.scope()
    }

    pub fn upload_sync_package(&self, input: &Path, state: &Path) -> Result<Value> {
        ensure!(
            pfs_core::platform::DURABLE_STORAGE_WRITES,
            "UNSUPPORTED_STORAGE_WRITE"
        );
        let store = self.store.as_ref();
        role::require_unmanaged(store)?;
        let input = input.canonicalize()?;
        let stamp = Stamp::at(&input)?;
        let mut file = stamp.open(&input)?;
        sync_format::check_envelope(&mut file, stamp.size)?;
        file.rewind()?;
        let mut frozen = tempfile::NamedTempFile::new_in(std::env::temp_dir().canonicalize()?)?;
        ensure!(
            std::io::copy(&mut (&mut file).take(stamp.size + 1), &mut frozen)? == stamp.size,
            "SYNC_INPUT_CHANGED"
        );
        stamp.check(&input, &file)?;
        let package = hash_path(frozen.path())?;
        let key = sync_format::object_key(&package)?;

        let state = private_dir(state)?;
        ensure!(
            pfs_core::platform::private_access(&state, false)?,
            "INSECURE_TRANSFER_HOME"
        );
        ensure!(
            !store.location().contains_path(&state),
            "TRANSFER_STATE_MUST_BE_SEPARATE"
        );
        let ticket = Ticket {
            format: 1,
            plugin_api: API,
            scope: store.scope()?,
            package: package.clone(),
        };
        fix_ticket(&safe_child(&state, Path::new("transfer.json"))?, &ticket)?;

        // Do not permit extra live writes in a fenced recovery replica.
        ensure!(
            !exists(store, pfs_core::vault::REPLICA_INTENT)?
                && !exists(store, pfs_core::vault::REPLICA_COMPLETE)?,
            "READ_ONLY_REPLICA"
        );
        let mut capabilities = probe(store, Some(PREFIX))?;
        ensure!(capabilities.can_publish, "PUBLISH_DISABLED");
        let mut attempted = false;
        if !exists(store, &key)? {
            attempted = true;
            transfer::create(
                store,
                &key,
                frozen.path(),
                &state,
                &mut capabilities.multipart,
            )?;
        }
        readback(store, &key, &package)?;
        Ok(json!({
            "package": package, "ciphertext_verified": true, "attempted_write": attempted,
            "instance":store.binding().instance,"capabilities":capabilities
        }))
    }

    pub fn download_sync_package(&self, package: &str, output: &Path) -> Result<Value> {
        let key = sync_format::object_key(package)?;
        let copy = readback(self.store.as_ref(), &key, package)?;
        let stamp = Stamp::at(copy.path())?;
        publish(output, |file| {
            ensure!(
                std::io::copy(&mut stamp.open(copy.path())?, file)? == stamp.size,
                "SYNC_INPUT_CHANGED"
            );
            Ok(())
        })?;
        Ok(
            json!({"package":package,"ciphertext_verified":true,"instance":self.store.binding().instance}),
        )
    }
}
