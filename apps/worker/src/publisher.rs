use crate::connect;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pfs_core::{
    Stamp, digest, platform, private_dir, publish,
    sync::{Journal, Position, Publisher, package::Key},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
pub(crate) struct Args {
    #[arg(long)]
    journal: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Inspect the journal and its local publisher authorization.
    Status,
    /// Explicitly bind the active, fully verified preview journal.
    Adopt {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        pin: PathBuf,
    },
    /// Queue an independently pinned encrypted request.
    Enqueue {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        package: String,
    },
    /// Publish or resume one frozen commit, then verify it by readback.
    Run {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Stop the old writer and freeze its handoff and pending requests.
    Stop {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        pin: PathBuf,
        #[arg(long)]
        next: PathBuf,
    },
    /// Verify the old writer's confirmed handoff, then activate explicitly.
    Activate {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        pin: PathBuf,
        /// Successful old host Run output from an independently trusted channel.
        #[arg(long)]
        old_confirmation: PathBuf,
        /// Hash of the exact old host report, from the same trusted channel.
        #[arg(long)]
        confirmation_sha256: String,
        #[arg(long)]
        confirm_old_stopped: bool,
    },
    /// Export the exact verified ciphertext for replay on another host.
    Export {
        #[command(flatten)]
        settings: Destination,
        #[arg(long)]
        pin: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(clap::Args)]
struct Destination {
    /// Storage binding for the same test destination on both hosts.
    #[arg(long)]
    destination: PathBuf,
    /// Local copy of the independently exchanged sync key.
    #[arg(long)]
    key: PathBuf,
}

fn read(path: &Path, expected: Option<&str>) -> Result<Value> {
    const MAX: u64 = 8192;
    let stamp = Stamp::at(path)?;
    let path = path.canonicalize()?;
    ensure!(stamp.size <= MAX, "SYNC_INPUT_TOO_LARGE");
    let mut file = stamp.open(&path)?;
    let mut bytes = Vec::with_capacity(stamp.size as usize);
    (&mut file).take(MAX + 1).read_to_end(&mut bytes)?;
    stamp.check(&path, &file)?;
    ensure!(bytes.len() as u64 == stamp.size, "SYNC_INPUT_CHANGED");
    if let Some(expected) = expected {
        pfs_core::sync_format::object_key(expected)?;
        ensure!(digest(&bytes) == expected, "WORKER_CONFIRMATION_CHANGED");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn pin(path: &Path) -> Result<Position> {
    Ok(serde_json::from_value(read(path, None)?)?)
}

impl Destination {
    fn load(&self, journal: &Path) -> Result<(pfs_storage::Session, String, Key)> {
        let session = connect(&self.destination, "PFS_STORAGE_DEST_AUTH")?;
        let scope = session.sync_destination_scope(journal)?;
        Ok((session, scope, Key::load(&self.key)?))
    }
}

pub(crate) fn run(args: Args) -> Result<Value> {
    ensure!(
        cfg!(unix) && platform::DURABLE_STORAGE_WRITES,
        "UNSUPPORTED_SYNC_JOURNAL"
    );
    let home = args.journal;
    let mut journal = Journal::open(&home)?;
    let home = home.canonicalize()?;
    Ok(match args.action {
        Action::Status => json!({
            "journal":journal.status()?,
            "authorization":journal.worker_authorization()?,
            "authoritative_publish":false
        }),
        Action::Adopt {
            settings,
            pin: path,
        } => {
            let (_, scope, key) = settings.load(&home)?;
            journal.worker_adopt(&scope, &pin(&path)?, &key)?;
            json!({"journal":journal.status()?,"authorization":journal.worker_authorization()?})
        }
        Action::Enqueue {
            settings,
            request,
            package,
        } => {
            let (_, scope, key) = settings.load(&home)?;
            json!(journal.worker_enqueue(&scope, &key, &request, &package)?)
        }
        Action::Run {
            settings,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            let (session, scope, key) = settings.load(&home)?;
            let temp = tempfile::tempdir_in(&home)?;
            let ciphertext = temp.path().join("commit.box");
            let Some(export) = journal.worker_prepare(&scope, &key, &ciphertext)? else {
                return Ok(json!({"disposition":"idle","journal":journal.status()?}));
            };
            let state = journal.status()?;
            let transfer = if state.state == "stopped" && state.verified == export.tip {
                // A retired host may reconstruct a lost confirmation using a
                // read-only recheck. Never re-create objects or write probes.
                let mut report = session.download_sync_package(
                    &export.package,
                    &temp.path().join("retired-readback.box"),
                )?;
                report["attempted_write"] = json!(false);
                report
            } else {
                let dir = private_dir(&home.join("worker-transfers"))?;
                session.upload_sync_package(&ciphertext, &dir.join(&export.package))?
            };
            ensure!(
                transfer["ciphertext_verified"] == true,
                "WORKER_READBACK_REQUIRED"
            );
            let readback = transfer["package"]
                .as_str()
                .context("WORKER_READBACK_REQUIRED")?;
            journal.worker_confirm(&scope, &key, &export, readback)?;
            let journal_status = journal.status()?;
            let authorization = journal
                .worker_authorization()?
                .context("WORKER_AUTHORIZATION_REQUIRED")?;
            json!({
                "format":1,
                "disposition":if journal_status.state=="stopped" {"handoff_confirmed"} else {"commit_confirmed"},
                "space_id":journal_status.space_id,
                "publisher":authorization.publisher,
                "destination_scope":scope,
                "package":export.package,
                "tip":export.tip,
                "ciphertext_verified":true,
                "attempted_write":transfer["attempted_write"],
                "authoritative_publish":false
            })
        }
        Action::Stop {
            settings,
            pin: path,
            next,
        } => {
            let (_, scope, key) = settings.load(&home)?;
            let next: Publisher = serde_json::from_value(read(&next, None)?)?;
            let stopped = journal.worker_stop(&scope, &pin(&path)?, next, &key)?;
            json!({
                "disposition":"handoff_pending_publish",
                "tip":stopped.tip,
                "package":stopped.package
            })
        }
        Action::Activate {
            settings,
            pin: path,
            old_confirmation,
            confirmation_sha256,
            confirm_old_stopped,
        } => {
            ensure!(confirm_old_stopped, "WORKER_OLD_STOP_CONFIRMATION_REQUIRED");
            let (session, scope, key) = settings.load(&home)?;
            let report = read(&old_confirmation, Some(&confirmation_sha256))?;
            let tip = pin(&path)?;
            let package = report["package"]
                .as_str()
                .context("WORKER_INVALID_CONFIRMATION")?;
            let space_id = journal.status()?.space_id;
            let old_publisher: Publisher = serde_json::from_value(report["publisher"].clone())
                .context("WORKER_INVALID_CONFIRMATION")?;
            ensure!(
                report["format"] == 1
                    && report["disposition"] == "handoff_confirmed"
                    && report["destination_scope"] == scope
                    && report["ciphertext_verified"] == true
                    && report["tip"] == json!(&tip)
                    && report["space_id"] == json!(space_id)
                    && old_publisher.epoch == tip.epoch,
                "WORKER_INVALID_CONFIRMATION"
            );
            let temp = tempfile::tempdir_in(&home)?;
            let ciphertext = temp.path().join("handoff.box");
            session.download_sync_package(package, &ciphertext)?;
            journal.worker_activate(&scope, &tip, package, &key, &ciphertext, &old_publisher)?;
            json!({
                "disposition":"active",
                "journal":journal.status()?,
                "authorization":journal.worker_authorization()?,
                "authoritative_publish":false
            })
        }
        Action::Export {
            settings,
            pin: path,
            output,
        } => {
            let (_, scope, key) = settings.load(&home)?;
            let temp = tempfile::tempdir_in(&home)?;
            let ciphertext = temp.path().join("commit.box");
            let export = journal.worker_export(&scope, &key, &pin(&path)?, &ciphertext)?;
            let body = std::fs::read(ciphertext)?;
            publish(&output, |file| Ok(file.write_all(&body)?))?;
            json!(export)
        }
    })
}
