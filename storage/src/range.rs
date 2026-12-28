//! Direct reads of a specific trusted recovery point. Never uses listings to
//! select a point or a generation, and never writes either to the backend.
use super::{
    transfer::{self, TrustedPoint},
    *,
};
use pfs_core::vault::{MAX_READ_BYTES, Object};

pub struct PointReader<'a> {
    store: &'a dyn Store,
    point: TrustedPoint,
}

impl Session {
    /// Open one immutable point with caller-supplied trust evidence.
    pub fn open_reader(
        &self,
        key: &Path,
        point: &str,
        replica: Option<&ReplicaPlan>,
        pin: Option<&RecoveryPin>,
    ) -> Result<PointReader<'_>> {
        ensure!(
            replica.is_none() || pin.is_none(),
            "CONFLICTING_TRUST_EVIDENCE"
        );
        let store = self.store.as_ref();
        Ok(PointReader {
            store,
            point: transfer::open_point(store, key, point, replica, pin)?,
        })
    }
}

impl PointReader<'_> {
    fn object(&self, asset: &str) -> Result<&Object> {
        let entry = self
            .point
            .plan
            .entries
            .iter()
            .find(|e| e.asset == asset)
            .context("UNKNOWN_ASSET")?;
        self.point
            .plan
            .objects
            .get(&entry.blob_id)
            .context("MISSING_MAPPING")
    }

    /// An opt-in whole-object fallback applies only to missing Range support or
    /// version evidence and only inside a caller-supplied ciphertext byte limit.
    pub fn read(
        &self,
        asset: &str,
        offset: u64,
        len: usize,
        max_whole_bytes: Option<u64>,
    ) -> Result<Vec<u8>> {
        ensure!(len <= MAX_READ_BYTES, "REQUEST_TOO_LARGE");
        let obj = self.object(asset)?;
        let name = format!("objects/{}.bin", obj.generation);
        let observed = self.store.stat(&name)?;
        let vault = &self.point.vault;
        let mut scratch = tempfile::tempfile()?;
        let attempted = vault.read_cipher_range(obj, observed.size, offset, len, |off, out| {
            scratch.set_len(0)?;
            scratch.rewind()?;
            self.store.read_pinned(
                &name,
                &mut scratch,
                &observed,
                Some((off, out.len() as u64)),
            )?;
            scratch.rewind()?;
            scratch.read_exact(out)?;
            Ok(())
        });
        match attempted {
            Err(e)
                if matches!(
                    e.to_string().as_str(),
                    "RANGE_UNSUPPORTED" | "RANGE_VERSION_UNAVAILABLE"
                ) =>
            {
                let Some(limit) = max_whole_bytes else {
                    return Err(e);
                };
                ensure!(obj.cipher_size <= limit, "WHOLE_OBJECT_LIMIT");
                let mut whole = transfer::scratch()?;
                self.store
                    .read_pinned(&name, whole.as_file_mut(), &observed, None)?;
                vault.verify_cipher_file(obj, whole.path())?;
                vault.read_cipher_file_at(obj, whole.path(), offset, len)
            }
            result => result,
        }
    }
}
