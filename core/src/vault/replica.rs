//! Shared, versioned plan used for independent verification and recovery.
use super::*;

pub const REPLICA_INTENT: &str = "replica.intent.json";
pub const REPLICA_COMPLETE: &str = "replica.complete.json";
pub const REPLICA_PLAN_MAX: u64 = 16 * 1024 * 1024;
pub const REPLICA_POINT_LIMIT: usize = 50_000;
const FORMAT: u32 = 1;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReplicaPlan {
    pub schema: u32,
    pub plugin_api: u32,
    pub from: String,
    pub to: String,
    pub source_scope: String,
    pub target_scope: String,
    pub vault: String,
    pub header: String,
    pub points: BTreeMap<String, String>,
}

pub fn canonical_id(value: &str) -> bool {
    uuid(value).is_ok()
}

fn is_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl ReplicaPlan {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == FORMAT && self.plugin_api == 1,
            "UNSUPPORTED_REPLICA_PLAN"
        );
        ensure!(
            !self.from.is_empty()
                && !self.to.is_empty()
                && self.from != self.to
                && self.from.len() <= 128
                && self.to.len() <= 128
                && is_digest(&self.source_scope)
                && is_digest(&self.target_scope)
                && is_digest(&self.header)
                && canonical_id(&self.vault)
                && !self.points.is_empty()
                && self.points.len() <= REPLICA_POINT_LIMIT
                && self
                    .points
                    .iter()
                    .all(|(p, h)| canonical_id(p) && is_digest(h)),
            "INVALID_REPLICA_PLAN"
        );
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "INVALID_REPLICA_PLAN"
        );
        Self::decode(&read_flag_bytes(&path.canonicalize()?)?)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let plan: Self = serde_json::from_slice(bytes)?;
        ensure!(plan.bytes()? == bytes, "INVALID_REPLICA_PLAN");
        Ok(plan)
    }

    pub fn point_digest(&self, point: &str) -> Result<&str> {
        Ok(self.points.get(point).context("REPLICA_POINT_UNKNOWN")?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = self.bytes()?;
        publish(path, |f| Ok(f.write_all(&bytes)?))
    }

    pub fn bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() as u64 <= REPLICA_PLAN_MAX,
            "INVALID_REPLICA_PLAN"
        );
        Ok(bytes)
    }
}

fn read_flag_bytes(path: &Path) -> Result<Vec<u8>> {
    let stamp = Stamp::at(path)?;
    ensure!(
        (2..=REPLICA_PLAN_MAX).contains(&stamp.size),
        "INVALID_REPLICA_PLAN"
    );
    let mut file = stamp.open(path)?;
    let mut bytes = Vec::new();
    (&mut file).take(stamp.size + 1).read_to_end(&mut bytes)?;
    stamp.check(path, &file)?;
    ensure!(bytes.len() as u64 == stamp.size, "REPLICA_FLAGS_CHANGED");
    Ok(bytes)
}

pub(super) fn replica_fence(root: &Path) -> Result<Option<ReplicaPlan>> {
    let flag = |name: &str| -> Result<Option<Vec<u8>>> {
        let path = safe_child(root, Path::new(name))?;
        if !path.try_exists()? {
            return Ok(None);
        }
        Ok(Some(read_flag_bytes(&path)?))
    };
    let intent = flag(REPLICA_INTENT)?;
    let complete = flag(REPLICA_COMPLETE)?;
    ensure!(intent == complete, "INCOMPLETE_REPLICA");
    intent.as_deref().map(ReplicaPlan::decode).transpose()
}
