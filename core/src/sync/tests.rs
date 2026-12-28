use super::*;
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    genesis: Genesis,
    pin: Position,
    file: Uuid,
    root: Uuid,
    a: Uuid,
    b: Uuid,
    other: Uuid,
}

fn actor() -> Publisher {
    Publisher {
        device: Uuid::new_v4(),
        host: Uuid::new_v4(),
        epoch: Uuid::new_v4(),
    }
}

impl Fixture {
    fn create() -> Result<Self> {
        let root = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let file = Uuid::new_v4();
        let other = Uuid::new_v4();
        let genesis = Genesis {
            format: LOG_FORMAT,
            space_id: Uuid::new_v4(),
            publisher: actor(),
            entries: [
                (root, None, "Root", true),
                (a, Some(root), "A", true),
                (b, Some(a), "B", true),
                (file, Some(root), "Trip.jpg", false),
                (other, Some(b), "Café.JPG", false),
            ]
            .into_iter()
            .map(|(id, parent, name, directory)| Entry {
                id,
                parent,
                name: name.into(),
                directory,
                name_rev: 0,
                parent_rev: 0,
            })
            .collect(),
        };
        let pin = genesis.position()?;
        Ok(Self {
            genesis,
            pin,
            file,
            root,
            a,
            b,
            other,
        })
    }

    fn initialize(&self, path: &Path, active: bool) -> Result<Journal> {
        if active {
            let p = &self.genesis.publisher;
            Journal::initialize(
                path,
                &self.genesis,
                &self.pin,
                Host {
                    device: p.device,
                    host: p.host,
                },
            )
        } else {
            Journal::join(path, &self.genesis, &self.pin)
        }
    }

    fn request(&self, name: Option<(&str, i64)>, parent: Option<(Uuid, i64)>) -> Request {
        let mut payload = BTreeMap::new();
        if let Some((name, _)) = name {
            payload.insert("name".into(), json!(name));
        }
        if let Some((parent, _)) = parent {
            payload.insert("parent_entry_id".into(), json!(parent));
        }
        Request {
            op_id: Uuid::new_v4(),
            space_id: self.genesis.space_id,
            actor_device: Uuid::new_v4(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: self.file,
            kind: match (name, parent) {
                (Some(_), Some(_)) => "entry.update",
                (Some(_), None) => "entry.rename",
                (None, Some(_)) => "entry.reparent",
                _ => panic!("empty test request"),
            }
            .into(),
            base_rev: None,
            expected_name_rev: name.map(|v| v.1),
            expected_parent_rev: parent.map(|v| v.1),
            payload_schema: 2,
            payload,
        }
    }

    fn adjudicate(&self, journal: &mut Journal, request: Request) -> Result<Commit> {
        journal.adjudicate_commit(request)
    }

    fn confirm(&self, journal: &mut Journal, commit: &Commit) -> Result<()> {
        journal.confirm_export(&commit.position()?)
    }
}

fn decision(commit: &Commit) -> &Decision {
    match &commit.event {
        Event::Decision { decision, .. } => decision,
        _ => panic!("expected a decision"),
    }
}
fn code(d: &Decision) -> &str {
    match d {
        Decision::Conflict { code, .. } | Decision::Rejected { code } => code,
        Decision::CommittedRemote { .. } => "committed_remote",
    }
}

#[test]
fn r02_receipt_offline_conflict_preserves_request_and_exact_retry() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let pubdir = d.path().join("writer");
    let clientdir = d.path().join("client");
    let mut writer = f.initialize(&pubdir, true)?;
    let mut client = f.initialize(&clientdir, false)?;
    let mut offline = f.request(None, Some((f.b, 0)));
    offline.actor_device = client.status()?.local.device;
    let accepted = client.enqueue(&offline)?;
    assert_eq!(accepted.disposition, "pending_publish");
    assert!(accepted.terminal.is_none());
    assert_eq!(client.entry(f.file)?.unwrap().parent, Some(f.root));
    drop(client);
    let mut client = Journal::open(&clientdir)?;
    assert_eq!(client.status()?.pending_count, 1);
    assert_eq!(client.enqueue(&offline)?.request, offline);

    let first = f.adjudicate(&mut writer, f.request(None, Some((f.a, 0))))?;
    let conflict = f.adjudicate(&mut writer, offline.clone())?;
    assert_eq!(code(decision(&conflict)), "PARENT_REV_CONFLICT");
    let mut changed = offline.clone();
    changed
        .payload
        .insert("parent_entry_id".into(), json!(f.root));
    assert_eq!(
        f.adjudicate(&mut writer, changed).unwrap_err().to_string(),
        "OP_ID_DIGEST_CONFLICT"
    );
    assert_eq!(f.adjudicate(&mut writer, offline.clone())?, conflict);
    assert_eq!(
        writer.receipt(offline.op_id)?.unwrap().disposition,
        "pending_publish"
    );
    assert_eq!(
        writer.entry(f.file).unwrap_err().to_string(),
        "UNVERIFIED_VIEW"
    );
    assert!(
        client
            .apply_pinned(std::slice::from_ref(&conflict), &conflict.position()?)
            .is_err()
    );
    client.apply_pinned(std::slice::from_ref(&first), &first.position()?)?;
    assert!(client.receipt(offline.op_id)?.unwrap().terminal.is_none());
    f.confirm(&mut writer, &conflict)?;
    client.apply_pinned(std::slice::from_ref(&conflict), &conflict.position()?)?;
    let r = client.receipt(offline.op_id)?.unwrap();
    assert_eq!(r.disposition, "conflict");
    assert_eq!(r.request, offline);
    let Some(Decision::Conflict { current, .. }) = r.terminal else {
        panic!("conflict lost");
    };
    assert_eq!(current.parent, Some(f.a));
    assert_eq!(current.parent_rev, 1);
    assert_eq!(client.status()?.pending_count, 0);
    assert_eq!(client.entry(f.file)?, writer.entry(f.file)?);
    Ok(())
}

#[test]
fn r02a_r02b_distinct_revisions_legacy_and_atomic_unicode_collision() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let mut writer = f.initialize(&d.path().join("writer"), true)?;
    let mut old = f.request(Some(("Lantern.jpg", 0)), None);
    old.command_schema = 1;
    old.payload_schema = 1;
    old.base_rev = old.expected_name_rev.take();
    assert_eq!(
        code(decision(&f.adjudicate(&mut writer, old.clone())?)),
        "committed_remote"
    );
    old.op_id = Uuid::new_v4();
    assert_eq!(
        code(decision(&f.adjudicate(&mut writer, old)?)),
        "NAME_REV_CONFLICT"
    );
    let mut move_old = f.request(None, Some((f.a, 0)));
    move_old.command_schema = 1;
    move_old.payload_schema = 1;
    move_old.base_rev = move_old.expected_parent_rev.take();
    assert_eq!(
        code(decision(&f.adjudicate(&mut writer, move_old)?)),
        "UNSUPPORTED_COMMAND_SCHEMA"
    );
    let m = f.adjudicate(&mut writer, f.request(None, Some((f.a, 0))))?;
    f.confirm(&mut writer, &m)?;
    let baseline = writer.entry(f.file)?.unwrap();
    assert_eq!((baseline.name_rev, baseline.parent_rev), (1, 1));
    let mut extra = f.request(Some(("Different.jpg", 1)), None);
    extra.expected_parent_rev = Some(1);
    for (request, expected) in [
        (
            f.request(Some(("old-name.jpg", 0)), Some((f.b, 1))),
            "NAME_REV_CONFLICT",
        ),
        (
            f.request(Some(("old-parent.jpg", 1)), Some((f.b, 0))),
            "PARENT_REV_CONFLICT",
        ),
        (
            f.request(Some(("CAFE\u{301}.jpg", 1)), Some((f.b, 1))),
            "DESTINATION_NAME_CONFLICT",
        ),
        (extra, "INVALID_EXPECTED_REVISION"),
    ] {
        let c = f.adjudicate(&mut writer, request)?;
        assert_eq!(code(decision(&c)), expected);
        if let Decision::Conflict { code, other, .. } = decision(&c)
            && code == "DESTINATION_NAME_CONFLICT"
        {
            assert_eq!(*other, Some(f.other));
        }
        f.confirm(&mut writer, &c)?;
        assert_eq!(writer.entry(f.file)?.unwrap(), baseline);
    }
    let mut cycle = f.request(None, Some((f.b, 0)));
    cycle.entity_id = f.a;
    assert_eq!(
        code(decision(&f.adjudicate(&mut writer, cycle)?)),
        "DIRECTORY_CYCLE"
    );
    let c = f.adjudicate(
        &mut writer,
        f.request(Some(("combined.jpg", 1)), Some((f.b, 1))),
    )?;
    f.confirm(&mut writer, &c)?;
    let now = writer.entry(f.file)?.unwrap();
    assert_eq!((now.name_rev, now.parent_rev), (2, 2));
    assert_eq!(now.name, "combined.jpg");
    assert_eq!(now.parent, Some(f.b));
    Ok(())
}

#[test]
fn pub_seq_stop_pin_handoff_restart_and_full_identity_replay() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let path1 = d.path().join("first");
    let path2 = d.path().join("second");
    let mut old = f.initialize(&path1, true)?;
    let mut new = f.initialize(&path2, false)?;
    let p = new.status()?.local.next_publisher();
    let r = f.request(Some(("first.png", 0)), None);
    let c1 = f.adjudicate(&mut old, r.clone())?;
    assert!(
        Journal::open(&path1)
            .err()
            .is_some_and(|e| e.to_string() == "SYNC_JOURNAL_BUSY")
    );
    assert_eq!(
        old.stop_for_handoff(&f.pin, p.clone())
            .unwrap_err()
            .to_string(),
        "UNEXPORTED_COMMITS"
    );
    f.confirm(&mut old, &c1)?;
    let handoff = old.stop_for_handoff(&c1.position()?, p.clone())?;
    let handoff_pin = handoff.position()?;
    assert!(new.activate_handoff(&handoff_pin).is_err());
    drop(old);
    drop(new);
    let mut old = Journal::open(&path1)?;
    let mut new = Journal::open(&path2)?;
    assert_eq!(old.status()?.state, "stopped");
    assert_eq!(f.adjudicate(&mut old, r.clone())?, c1);
    assert_eq!(
        f.adjudicate(&mut old, f.request(None, Some((f.a, 0))))
            .unwrap_err()
            .to_string(),
        "NOT_DESIGNATED_PUBLISHER"
    );
    f.confirm(&mut old, &handoff)?;
    new.apply_pinned(&[c1.clone(), handoff.clone()], &handoff_pin)?;
    assert!(old.activate_handoff(&handoff_pin).is_err());
    new.activate_handoff(&handoff_pin)?;
    assert_eq!(new.adjudicate_commit(r)?, c1);
    let c3 = new.adjudicate_commit(f.request(None, Some((f.a, 0))))?;
    assert_eq!(c3.seq, 3);
    assert_eq!(c3.parent, handoff_pin);
    assert_eq!(c3.position()?.epoch, p.epoch);
    assert_eq!(c1.position()?.epoch, f.genesis.publisher.epoch);
    new.confirm_export(&c3.position()?)?;
    old.apply_pinned(std::slice::from_ref(&c3), &c3.position()?)?;
    old.apply_pinned(&[c1, handoff], &handoff_pin)?;
    assert_eq!(old.status()?.verified, c3.position()?);
    assert_eq!(old.entry(f.file)?, new.entry(f.file)?);
    assert!(old.confirm_export(&c3.position()?).is_err());
    let reused = Publisher {
        device: Uuid::new_v4(),
        host: Uuid::new_v4(),
        epoch: f.genesis.publisher.epoch,
    };
    assert_eq!(
        new.stop_for_handoff(&c3.position()?, reused)
            .unwrap_err()
            .to_string(),
        "EPOCH_ALREADY_USED"
    );
    assert_eq!(new.status()?.state, "active");
    Ok(())
}

#[test]
fn invalid_batch_rolls_back_and_pinned_fork_locks_out_new_updates() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let mut writer = f.initialize(&d.path().join("w"), true)?;
    let mut client = f.initialize(&d.path().join("c"), false)?;
    let first = f.adjudicate(&mut writer, f.request(Some(("rename.jpg", 0)), None))?;
    let valid = f.adjudicate(&mut writer, f.request(None, Some((f.b, 0))))?;
    let mut invalid = valid.clone();
    let Event::Decision { decision, .. } = &mut invalid.event else {
        unreachable!()
    };
    *decision = Decision::Rejected {
        code: "FABRICATED".into(),
    };
    let bad_pin = invalid.position()?;
    assert_eq!(
        client
            .apply_pinned(&[first.clone(), invalid], &bad_pin)
            .unwrap_err()
            .to_string(),
        "DECISION_DOES_NOT_REPLAY"
    );
    assert!(client.commit(1)?.is_none());
    assert_eq!(client.status()?.position, f.pin);
    let mut wrong_pin = valid.position()?;
    wrong_pin.hash = "invalid".into();
    assert!(
        client
            .apply_pinned(&[first.clone(), valid.clone()], &wrong_pin)
            .is_err()
    );
    client.apply_pinned(&[first.clone(), valid.clone()], &valid.position()?)?;
    let mut fork = first;
    fork.publisher.epoch = Uuid::new_v4();
    let fork_pin = fork.position()?;
    assert_eq!(
        client
            .apply_pinned(&[fork], &fork_pin)
            .unwrap_err()
            .to_string(),
        "SYNC_FORK"
    );
    assert_eq!(client.status()?.state, "needs_review");
    assert_eq!(client.status()?.position, valid.position()?);
    assert!(client.apply_pinned(&[], &valid.position()?).is_err());
    assert_eq!(
        client
            .db
            .query_row("SELECT count(*) FROM sync_evidence", [], |r| r
                .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn missing_terminal_transaction_leaves_queue_and_does_not_consume_sequence() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let path = d.path().join("writer");
    let mut j = f.initialize(&path, true)?;
    let mut request = f.request(Some(("retry.jpg", 0)), None);
    request.actor_device = j.status()?.local.device;
    j.enqueue(&request)?;
    j.db.execute_batch("CREATE TRIGGER abort_once BEFORE UPDATE ON publisher_state WHEN NEW.head_seq > 0 BEGIN SELECT raise(ABORT,'injected'); END;")?;
    assert!(f.adjudicate(&mut j, request.clone()).is_err());
    assert_eq!(j.status()?.position, f.pin);
    assert!(j.commit(1)?.is_none());
    assert_eq!(j.entry(f.file)?.unwrap().name, "Trip.jpg");
    assert_eq!(
        j.receipt(request.op_id)?.unwrap().disposition,
        "pending_publish"
    );
    let inherited = j._lock.0.try_clone()?;
    assert_eq!(
        Journal::open(&path)
            .err()
            .context("LOCK_NOT_HELD")?
            .to_string(),
        "SYNC_JOURNAL_BUSY"
    );
    drop(j);
    let mut j = Journal::open(&path)?;
    drop(inherited);
    j.db.execute_batch("DROP TRIGGER abort_once")?;
    let c = f.adjudicate(&mut j, request.clone())?;
    assert_eq!(c.position()?.seq, 1);
    assert_eq!(f.adjudicate(&mut j, request.clone())?, c);
    f.confirm(&mut j, &c)?;
    assert_eq!(
        j.receipt(request.op_id)?.unwrap().disposition,
        "committed_remote"
    );
    assert_eq!(j.status()?.pending_count, 0);
    Ok(())
}

#[test]
fn publisher_freezes_on_trusted_rollback_and_copies_lack_write_authority() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let home = d.path().join("home");
    let (mut active, genesis) = Journal::bootstrap(&home, f.genesis.entries.clone())?;
    let initial = genesis.position()?;
    let mut follower = Journal::join(&d.path().join("follower"), &genesis, &initial)?;
    let mut request = f.request(Some(("never duplicated.png", 0)), None);
    request.space_id = genesis.space_id;
    request.actor_device = active.status()?.local.device;
    assert_ne!(follower.status()?.local, active.status()?.local);
    assert_eq!(
        follower
            .adjudicate(request.clone())
            .unwrap_err()
            .to_string(),
        "NOT_DESIGNATED_PUBLISHER"
    );
    let position = active.adjudicate_commit(request.clone())?.position()?;
    active.confirm_export(&position)?;
    drop(active);
    let copied = private_dir(&d.path().join("copy"))?;
    for name in ["sync-owner.lock", "sync.sqlite"] {
        fs::copy(home.join(name), copied.join(name))?;
    }
    assert_eq!(
        Journal::open(&copied)
            .err()
            .context("COPY_OPENED")?
            .to_string(),
        "JOURNAL_LOCATION_CHANGED"
    );
    let mut active = Journal::open(&home)?;
    assert_eq!(
        active.check_remote_tip(&initial).unwrap_err().to_string(),
        "COMMIT_ROLLBACK"
    );
    assert_eq!(active.status()?.state, "needs_review");
    assert_eq!(active.status()?.verified, position);
    assert_eq!(
        active.adjudicate(request.clone())?.disposition,
        "committed_remote"
    );
    request.op_id = Uuid::new_v4();
    assert!(active.adjudicate(request).is_err());
    assert_eq!(active.evidence(1)?[0]["reason"], "COMMIT_ROLLBACK");
    assert!(active.export_batch(&position, 1).is_err());
    Ok(())
}

#[test]
fn disconnected_batch_cannot_create_fork_evidence() -> Result<()> {
    let d = TempDir::new()?;
    let f = Fixture::create()?;
    let mut writer = f.initialize(&d.path().join("w"), true)?;
    let mut follower = f.initialize(&d.path().join("f"), false)?;
    let known = f.adjudicate(&mut writer, f.request(Some(("first.png", 0)), None))?;
    let tip = f.adjudicate(&mut writer, f.request(None, Some((f.a, 0))))?;
    follower.apply_pinned(&[known.clone(), tip.clone()], &tip.position()?)?;
    let mut detached = known;
    detached.publisher.epoch = Uuid::new_v4();
    assert_eq!(
        follower
            .apply_pinned(&[detached, tip.clone()], &tip.position()?)
            .unwrap_err()
            .to_string(),
        "COMMIT_BATCH_DISCONTINUITY"
    );
    assert_eq!(follower.status()?.state, "follower");
    assert!(follower.evidence(1)?.is_empty());
    Ok(())
}

#[test]
fn envelope_rejects_explicit_null_and_stabilizes_key_order() -> Result<()> {
    let f = Fixture::create()?;
    let request = f.request(Some(("x", 0)), None);
    let mut value = serde_json::to_value(&request)?;
    value["expected_parent_rev"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<Request>(value).is_err());
    let encoded = serde_json::to_string_pretty(&request)?;
    let decoded: Request = serde_json::from_str(&encoded)?;
    assert_eq!(request.fingerprint()?, decoded.fingerprint()?);
    Ok(())
}
