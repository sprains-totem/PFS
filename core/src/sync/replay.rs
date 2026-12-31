//! Detached, externally pinned inventory of frozen journal commit packages.
//! A manifest cannot assert publication or freshness by itself.
use super::{
    Commit, Journal, MAX_BATCH, Position, batch_positions,
    package::{Bundle, Key, input_path},
};
use crate::{Stamp, digest, publish, sync_format};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const FORMAT: u32 = 1;
const MAX_SEGMENTS: usize = 64;
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_BYTES: u64 = sync_format::MAX_PACKAGE;
const MAX_COMMITS: usize = 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Segment {
    after: Position,
    tip: Position,
    package: String,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayManifest {
    format: u32,
    space_id: Uuid,
    after: Position,
    tip: Position,
    segments: Vec<Segment>,
}

impl ReplayManifest {
    /// Build an inventory from ordered, frozen encrypted packages. This reads
    /// no journal and does not attest that the batch was published. Require an
    /// independently verified terminal position from the operator.
    fn build(key: &Key, paths: &[PathBuf], expected_tip: &Position) -> Result<Self> {
        ensure!(
            (1..=MAX_SEGMENTS).contains(&paths.len()),
            "INVALID_REPLAY_SEGMENTS"
        );
        let mut segments = Vec::with_capacity(paths.len());
        let mut remaining = MAX_BYTES;
        let mut space_id = None;
        for path in paths {
            let (bundle, package, size) = Bundle::read(key, path, None, remaining)?;
            remaining -= size;
            let Bundle::Commits { after, commits } = bundle else {
                bail!("WRONG_SYNC_BUNDLE_KIND");
            };
            let first = commits.first().context("INVALID_SYNC_BATCH")?;
            let space = space_id.get_or_insert(first.space_id);
            ensure!(*space == first.space_id, "WRONG_SPACE");
            let tip = commits.last().context("INVALID_SYNC_BATCH")?.position()?;
            segments.push(Segment {
                after,
                tip,
                package,
                size,
            });
        }
        let first = segments.first().context("INVALID_REPLAY_SEGMENTS")?;
        let last = segments.last().context("INVALID_REPLAY_SEGMENTS")?;
        ensure!(&last.tip == expected_tip, "COMMIT_PIN_MISMATCH");
        let manifest = Self {
            format: FORMAT,
            space_id: space_id.context("WRONG_SPACE")?,
            after: first.after.clone(),
            tip: last.tip.clone(),
            segments,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn write(&self, path: &Path) -> Result<String> {
        self.validate()?;
        let path = input_path(path)?;
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() as u64 <= MAX_MANIFEST,
            "INVALID_REPLAY_MANIFEST_SIZE"
        );
        publish(&path, |file| Ok(file.write_all(&bytes)?))?;
        Ok(digest(bytes))
    }

    /// Hash the exact input bytes before accepting metadata. The hexadecimal
    /// digest must come from the trusted channel, not from the object listing.
    pub fn read(path: &Path, expected_digest: &str) -> Result<Self> {
        sync_format::object_key(expected_digest).context("INVALID_REPLAY_MANIFEST_PIN")?;
        let path = input_path(path)?;
        let stamp = Stamp::at(&path)?;
        ensure!(stamp.size <= MAX_MANIFEST, "INVALID_REPLAY_MANIFEST_SIZE");
        let mut file = stamp.open(&path)?;
        let mut bytes = Vec::with_capacity(stamp.size as usize);
        (&mut file).take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
        stamp.check(&path, &file)?;
        ensure!(
            bytes.len() as u64 == stamp.size,
            "INVALID_REPLAY_MANIFEST_SIZE"
        );
        ensure!(
            digest(&bytes) == expected_digest,
            "REPLAY_MANIFEST_PIN_MISMATCH"
        );
        let manifest: Self = serde_json::from_slice(&bytes)?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.format == FORMAT, "UNSUPPORTED_REPLAY_MANIFEST");
        ensure!(!self.space_id.is_nil(), "INVALID_SYNC_ID");
        self.after.validate()?;
        self.tip.validate()?;
        ensure!(
            (1..=MAX_SEGMENTS).contains(&self.segments.len()),
            "INVALID_REPLAY_SEGMENTS"
        );
        ensure!(
            (1..=MAX_COMMITS as i64).contains(&(self.tip.seq - self.after.seq)),
            "INVALID_REPLAY_COMMIT_COUNT"
        );
        let mut remaining = MAX_BYTES;
        let mut after = &self.after;
        let mut packages = BTreeSet::new();
        for segment in &self.segments {
            segment.tip.validate()?;
            ensure!(&segment.after == after, "COMMIT_BATCH_DISCONTINUITY");
            ensure!(
                (1..=MAX_BATCH as i64).contains(&(segment.tip.seq - after.seq)),
                "INVALID_SYNC_BATCH"
            );
            after = &segment.tip;
            sync_format::object_key(&segment.package)?;
            ensure!(
                packages.insert(&segment.package),
                "DUPLICATE_REPLAY_PACKAGE"
            );
            ensure!(
                (sync_format::MIN_PACKAGE..=remaining).contains(&segment.size),
                "INVALID_SYNC_PACKAGE_SIZE"
            );
            remaining -= segment.size;
        }
        ensure!(after == &self.tip, "COMMIT_PIN_MISMATCH");
        Ok(())
    }

    fn load(&self, key: &Key, paths: &[PathBuf]) -> Result<(Vec<Commit>, Vec<Position>)> {
        self.validate()?;
        ensure!(
            paths.len() == self.segments.len(),
            "REPLAY_PACKAGE_COUNT_MISMATCH"
        );
        let count = (self.tip.seq - self.after.seq) as usize;
        let mut all = Vec::with_capacity(count);
        let mut positions = Vec::with_capacity(count);
        for (path, segment) in paths.iter().zip(&self.segments) {
            let (bundle, _, size) = Bundle::read(key, path, Some(&segment.package), segment.size)?;
            ensure!(size == segment.size, "INVALID_SYNC_PACKAGE_SIZE");
            let Bundle::Commits { after, mut commits } = bundle else {
                bail!("WRONG_SYNC_BUNDLE_KIND");
            };
            ensure!(segment.after == after, "COMMIT_BATCH_DISCONTINUITY");
            let mut checked = batch_positions(&after, &commits, self.space_id)?;
            ensure!(checked.last() == Some(&segment.tip), "COMMIT_PIN_MISMATCH");
            all.append(&mut commits);
            positions.append(&mut checked);
        }
        ensure!(all.len() == count, "INVALID_REPLAY_COMMIT_COUNT");
        Ok((all, positions))
    }
}

impl Journal {
    /// Inventory a complete range terminating at an already verified position.
    pub fn build_replay(
        &self,
        key: &Key,
        paths: &[PathBuf],
        tip: &Position,
    ) -> Result<ReplayManifest> {
        let s = super::state(&self.db)?;
        ensure!(s.mode != "needs_review", "SYNC_EXPORT_BLOCKED");
        tip.validate()?;
        ensure!(
            tip.seq <= s.verified.seq && super::known_at(&self.db, tip.seq)?.as_ref() == Some(tip),
            "UNVERIFIED_REPLAY_TIP"
        );
        let manifest = ReplayManifest::build(key, paths, tip)?;
        ensure!(manifest.space_id == s.space, "WRONG_SPACE");
        ensure!(
            super::known_at(&self.db, manifest.after.seq)?.as_ref() == Some(&manifest.after),
            "UNKNOWN_REPLAY_BASE"
        );
        Ok(manifest)
    }

    /// Check the externally pinned manifest and all of its referenced packages
    /// before one transaction can mutate the directory or receipts.
    pub fn apply_replay(
        &mut self,
        key: &Key,
        manifest_path: &Path,
        expected_digest: &str,
        paths: &[PathBuf],
        current: bool,
    ) -> Result<()> {
        let manifest = ReplayManifest::read(manifest_path, expected_digest)?;
        let s = super::state(&self.db)?;
        ensure!(s.space == manifest.space_id, "WRONG_SPACE");
        ensure!(s.mode != "needs_review", "SYNC_APPLY_BLOCKED");
        let (commits, positions) = manifest.load(key, paths)?;
        self.apply_authenticated(&manifest.after, &commits, positions, &manifest.tip, current)
    }
}
