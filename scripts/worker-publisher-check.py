"""Verify explicit Worker publisher handoff using synthetic requests and storage."""
import argparse
import fcntl
import hashlib
import json
import sqlite3
import subprocess
import tempfile
import threading
import uuid
from pathlib import Path
from runpy import run_path

BIN = Path(__file__).resolve().parents[1] / "target/release"
ENV = {"PFS_STORAGE_AUTH": "example:synthetic", "PFS_STORAGE_DEST_AUTH": "example:synthetic"}


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def call(*cmd, code=None, save=None):
    proc = subprocess.run(cmd, capture_output=True, env=ENV, timeout=60)
    assert proc.returncode == bool(code), (cmd, proc.stdout, proc.stderr)
    if save is not None:
        save.write_bytes(proc.stdout)
    out = json.loads(proc.stderr if code else proc.stdout)
    if code:
        assert out["code"] == code, (cmd, out)
    return out


def execute(root, endpoint=None):
    def save(name, data):
        path = root / name
        path.write_text(json.dumps(data), encoding="utf8")
        return path

    old, new, wrong = [root / n for n in ("old", "new", "wrong")]
    manual = lambda h: [BIN / "pfs", "sync-preview", "--journal", h]
    worker = lambda h: [BIN / "pfs-worker", "publish-preview", "--journal", h]
    key, other_key = [root / n for n in ("sync.key", "different.key")]
    call(*manual(old), "keygen", key)
    call(*manual(old), "keygen", other_key)
    top, item = [str(uuid.uuid4()) for _ in range(2)]
    entries = save("entries", [
        dict(id=top, parent=None, name="Top", directory=True, name_rev=0, parent_rev=0),
        dict(id=item, parent=top, name="Original", directory=False, name_rev=0, parent_rev=0),
    ])
    initial = call(*manual(old), "bootstrap", entries)
    initial_pin = save("initial-pin", initial["verified"])
    genesis = root / "genesis.box"
    call(*manual(old), "export-genesis", key, genesis)
    status = call(*manual(new), "join", key, genesis, initial_pin)
    call(*manual(wrong), "join", key, genesis, initial_pin)
    new_identity = save("new-id", call(*manual(new), "handoff-identity"))
    wrong_identity = save("wrong-id", call(*manual(wrong), "handoff-identity"))
    bucket = root / "bucket"
    for name in ("probe", "sync-v1"):
        (bucket / "test" / name).mkdir(parents=True)
    binding = dict(instance="worker-test", prefix="test", region="us-east-1",
                   plugin="s3" if endpoint else "local",
                   root=f"http://127.0.0.1:{endpoint.server_port}/bucket/" if endpoint else str(bucket))
    dest = save("binding", binding)
    settings = ["--destination", dest, "--key", key]
    run = ["run", *settings, "--allow-test-writes"]
    assert call(BIN / "pfs-worker", "describe")["publisher_preview"]["authoritative_publish"] is False
    call(*worker(new), "adopt", *settings, "--pin", initial_pin, code="NOT_DESIGNATED_PUBLISHER")
    call(*worker(new), *run, code="WORKER_AUTHORIZATION_REQUIRED")
    with (old / "sync-owner.lock").open("rb") as held_lock:
        fcntl.flock(held_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for host in (worker(old), manual(old)):
            assert call(*host, "status", code="SYNC_JOURNAL_BUSY")["retryable"]
    call(*worker(old), "adopt", *settings, "--pin", initial_pin)
    call(*worker(old), "adopt", *settings, "--pin", initial_pin)
    with sqlite3.connect(old / "sync.sqlite") as db:
        assert db.execute("PRAGMA user_version").fetchone() == (2,)
    call(*worker(old), "run", *settings, code="ACTIVE_CONSENT_REQUIRED")
    call(*worker(old), "run", "--destination", dest, "--key", other_key,
         "--allow-test-writes", code="WORKER_KEY_CHANGED")
    if not endpoint:
        replacement = root / "moved"
        bucket.rename(replacement)
        (bucket / "test").mkdir(parents=True)
        call(*worker(old), *run, code="WORKER_BINDING_CHANGED")
        (bucket / "test").rmdir()
        bucket.rmdir()
        replacement.rename(bucket)

    def request(name, expected, value, should_export=True, op=None):
        data = dict(op_id=op or str(uuid.uuid4()), space_id=initial["space_id"],
                    actor_device=status["local"]["device"], command_schema=2,
                    entity="entry", entity_id=item, kind="entry.rename", payload_schema=2,
                    expected_name_rev=expected, payload=dict(name=value))
        path = save(name, data)
        assert call(*manual(new), "enqueue", path)["terminal"] is None
        box = root / (name + ".box")
        if should_export:
            result = call(*manual(new), "export-request", key, data["op_id"], box)
            return data, ["--request", box, "--package", result["package"]]
        return data

    first, first_args = request("first", 0, "First")
    assert call(*worker(old), "enqueue", *settings, *first_args)["terminal"] is None
    call(*manual(old), "adjudicate", key, first_args[1], "--package", first_args[-1],
         code="WORKER_PUBLISHER_BOUND")
    call(*manual(old), "enqueue", root / "first", code="WORKER_PUBLISHER_BOUND")
    call(*manual(old), "confirm", initial_pin, code="WORKER_PUBLISHER_BOUND")
    call(*manual(old), "stop", initial_pin, new_identity, code="WORKER_PUBLISHER_BOUND")
    call(*worker(old), "enqueue", *settings, *first_args)
    assert call(*worker(old), "status")["journal"]["pending_count"] == 1
    call(*worker(old), "enqueue", *settings, *first_args[:-1], "f" * 64,
         code="SYNC_PACKAGE_DIGEST_MISMATCH")
    changed_scope = save("changed-binding", dict(binding, instance="different"))
    call(*worker(old), "run", "--destination", changed_scope, "--key", key,
         "--allow-test-writes", code="WORKER_BINDING_CHANGED")
    if endpoint:
        assert not endpoint.business_writes
    if endpoint:
        endpoint.mode = "sync-uncertain"
        call(*worker(old), *run, code="WRITE_UNKNOWN")
        assert call(*manual(old), "receipt", first["op_id"])["terminal"] is None
        assert call(*worker(old), "status")["journal"]["verified"]["seq"] == 0
        call(*worker(old), "stop", *settings, "--pin", initial_pin, "--next", new_identity,
             code="UNEXPORTED_COMMITS")
        no_commit = root / "unexpected-unverified.box"
        call(*manual(old), "export-commits", key, initial_pin, no_commit, code="NO_SYNC_COMMITS")
        endpoint.mode = ""
    committed = call(*worker(old), *run)
    assert committed["tip"]["seq"] == 1
    if endpoint:
        assert not committed["attempted_write"]
    old_receipt = call(*manual(old), "receipt", first["op_id"])
    assert old_receipt["terminal"]["entry"]["name"] == "First"
    assert call(*worker(old), "enqueue", *settings, *first_args) == old_receipt
    assert call(*worker(old), *run)["disposition"] == "idle"
    first_pin = save("first-pin", committed["tip"])
    first_bundle = root / "first-commit.box"
    call(*worker(old), "export", *settings, "--pin", first_pin, "--output", first_bundle)
    assert sha(first_bundle) == committed["package"]
    call(*manual(new), "apply", key, first_bundle, first_pin)

    moved, moved_args = request("moved", 1, "Handoff queue")
    private = request("local-only", 2, "Unsent", False)
    call(*worker(old), "enqueue", *settings, *moved_args)
    stop = ["stop", *settings, "--pin", first_pin, "--next", new_identity]
    handoff = call(*worker(old), *stop)
    assert handoff == call(*worker(old), *stop)
    assert handoff["tip"]["seq"] == 2
    call(*worker(old), *stop[:-1], wrong_identity, code="WORKER_HANDOFF_CHANGED")
    handoff_pin = save("handoff-pin", handoff["tip"])
    uncertain = save("uncertain", handoff)
    activate = ["activate", *settings, "--pin", handoff_pin]
    proof = ["--old-confirmation", uncertain, "--confirmation-sha256", sha(uncertain)]
    call(*worker(new), *activate, *proof, code="WORKER_OLD_STOP_CONFIRMATION_REQUIRED")
    call(*worker(new), *activate, *proof, "--confirm-old-stopped", code="WORKER_INVALID_CONFIRMATION")
    assert call(*worker(new), "status")["journal"]["state"] == "follower"
    confirmation = root / "confirmed-handoff"
    if endpoint:
        endpoint.mode = "sync-uncertain"
        call(*worker(old), *run, code="WRITE_UNKNOWN")
        assert call(*worker(old), "status")["journal"]["verified"]["seq"] == 1
        endpoint.mode = ""
    confirmed = call(*worker(old), *run, save=confirmation)
    assert confirmed["disposition"] == "handoff_confirmed" and confirmed["package"] == handoff["package"]
    if endpoint:
        assert not confirmed["attempted_write"]
        assert [k for k in endpoint.business_writes if "/sync-v1/" in k and "/sync-v1/probe-" not in k] == [
            f"test/sync-v1/{item['package']}.bin" for item in (committed, confirmed)
        ], endpoint.business_writes
    handoff_bundle = root / "handoff-export.box"
    call(*worker(old), "export", *settings, "--pin", handoff_pin, "--output", handoff_bundle)
    assert sha(handoff_bundle) == handoff["package"]
    assert b"Handoff queue" not in handoff_bundle.read_bytes()
    call(*manual(new), "apply", key, handoff_bundle, handoff_pin)
    call(*manual(new), "activate", handoff_pin, code="WORKER_ACTIVATION_REQUIRED")
    with sqlite3.connect(new / "sync.sqlite") as db:
        assert db.execute("PRAGMA user_version").fetchone() == (1,)
    proof = ["--old-confirmation", confirmation, "--confirmation-sha256", sha(confirmation)]
    call(*worker(new), *activate, *proof[:-1], "f" * 64, "--confirm-old-stopped",
         code="WORKER_CONFIRMATION_CHANGED")
    call(*worker(wrong), *activate, *proof, "--confirm-old-stopped",
         code="NOT_DESIGNATED_PUBLISHER")
    selected = call(*worker(new), *activate, *proof, "--confirm-old-stopped")
    assert selected == call(*worker(new), *activate, *proof, "--confirm-old-stopped")
    assert selected["journal"]["state"] == "active"
    assert selected["journal"]["publisher"]["epoch"] != confirmed["publisher"]["epoch"]
    assert selected["authorization"]["source_package"] == handoff["package"]
    assert call(*worker(old), "enqueue", *settings, *first_args) == old_receipt
    after = call(*worker(new), *run)
    assert after["tip"]["seq"] == 3 and after["tip"]["epoch"] == selected["journal"]["publisher"]["epoch"]
    assert call(*worker(new), *run)["disposition"] == "idle"
    assert call(*manual(new), "receipt", private["op_id"])["terminal"] is None
    assert call(*manual(new), "receipt", moved["op_id"])["terminal"]["entry"]["name"] == "Handoff queue"
    replay = call(*worker(new), "enqueue", *settings, *first_args)
    assert replay["position"] == old_receipt["position"] and replay["terminal"] == old_receipt["terminal"]
    # A third sender can produce different authenticated bytes with the same
    # operation identity only by making that request in its own queue.
    wrong_actor = call(*manual(wrong), "status")["local"]["device"]
    changed = save("changed", dict(first, actor_device=wrong_actor, payload={"name": "Different"}))
    call(*manual(wrong), "enqueue", changed)
    changed_box = root / "changed.box"
    changed_package = call(*manual(wrong), "export-request", key, first["op_id"], changed_box)["package"]
    call(*worker(new), "enqueue", *settings, "--request", changed_box, "--package", changed_package,
         code="OP_ID_DIGEST_CONFLICT")
    call(*worker(old), "enqueue", *settings, "--request", changed_box, "--package", changed_package,
         code="OP_ID_DIGEST_CONFLICT")
    call(*worker(old), "enqueue", *settings, *moved_args)  # original pending receipt remains inspectable
    write_count = len(endpoint.business_writes) if endpoint else None
    assert call(*worker(old), *run)["tip"] == confirmed["tip"]
    if endpoint:
        assert len(endpoint.business_writes) == write_count
        endpoint.mode = "revoked"
        third, third_args = request_for_active(new, key, manual, private)
        call(*worker(new), "enqueue", *settings, *third_args)
        call(*worker(new), *run, code="PERMISSION_REQUIRED")
        assert call(*manual(new), "receipt", third["op_id"])["terminal"] is None
        endpoint.mode = ""
        assert call(*worker(new), *run)["tip"]["seq"] == 4
    # A retired journal cannot follow or resume. On that same machine,
    # use a fresh follower identity and replay verified history before the
    # currently authorized writer explicitly hands off again.
    third_pin = save("third-pin", after["tip"])
    third_bundle = root / "third.box"
    call(*worker(new), "export", *settings, "--pin", third_pin, "--output", third_bundle)
    call(*manual(old), "apply", key, third_bundle, third_pin, code="WORKER_PUBLISHER_BOUND")
    revived = root / "return-to-old-new-journal"
    call(*manual(revived), "join", key, genesis, initial_pin)
    for commit_file, commit_pin in ((first_bundle, first_pin), (handoff_bundle, handoff_pin),
                                    (third_bundle, third_pin)):
        call(*manual(revived), "apply", key, commit_file, commit_pin)
    latest_pin = third_pin
    if endpoint:
        latest_pin = save("fourth-pin", call(*worker(new), "status")["journal"]["verified"])
        fourth_bundle = root / "fourth.box"
        call(*worker(new), "export", *settings, "--pin", latest_pin, "--output", fourth_bundle)
        call(*manual(revived), "apply", key, fourth_bundle, latest_pin)
    back_identity = save("back-id", call(*manual(revived), "handoff-identity"))
    back_stop = call(*worker(new), "stop", *settings, "--pin", latest_pin, "--next", back_identity)
    back_pin = save("back-pin", back_stop["tip"])
    back_confirmation = root / "back-confirmed"
    call(*worker(new), *run, save=back_confirmation)
    back_activate = ("--old-confirmation", back_confirmation, "--confirmation-sha256",
                     sha(back_confirmation), "--confirm-old-stopped")
    call(*worker(old), "activate", *settings, "--pin", back_pin, *back_activate,
         code="NOT_DESIGNATED_PUBLISHER")
    assert call(*worker(revived), "activate", *settings, "--pin", back_pin,
                *back_activate)["journal"]["state"] == "active"
    restored_receipt = call(*manual(revived), "receipt", first["op_id"])
    assert restored_receipt["terminal"] == old_receipt["terminal"]
    assert restored_receipt["position"] == old_receipt["position"]
    assert call(*worker(old), "status")["journal"]["state"] == "stopped"
    call(*manual(revived), "check-tip", first_pin, code="COMMIT_ROLLBACK")
    assert call(*manual(revived), "evidence")[0]["reason"] == "COMMIT_ROLLBACK"
    call(*worker(revived), *run, code="WORKER_PUBLISHER_BLOCKED")
    # Neither retired writer may publish a new command for its previous epoch.
    assert call(*worker(old), *run)["tip"] == confirmed["tip"]
    assert call(*worker(new), *run)["tip"] == back_stop["tip"]
    print("PASS Worker publisher", "S3 fault endpoint" if endpoint else "local")


def request_for_active(new, key, manual, private):
    # Existing local outbox can still export its unsent request. The Worker
    # decides only after the operator approves its independently pinned box.
    path = new.parent / "explicit-old-outbox-request.box"
    package = call(*manual(new), "export-request", key, private["op_id"], path)["package"]
    return private, ["--request", path, "--package", package]


def main():
    global BIN
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("backend", choices=["local", "faults"])
    args.add_argument("--bins", type=Path, default=BIN)
    opts = args.parse_args()
    BIN = opts.bins.resolve()
    with tempfile.TemporaryDirectory(prefix="pfs-worker-publisher-") as tmp:
        root = Path(tmp)
        if opts.backend == "local":
            execute(root)
        else:
            module = run_path(str(Path(__file__).with_name("storage-faults.py")))
            with module["Endpoint"]() as endpoint:
                thread = threading.Thread(target=endpoint.serve_forever, daemon=True)
                thread.start()
                try:
                    execute(root, endpoint)
                finally:
                    endpoint.shutdown()
                    thread.join()


if __name__ == "__main__":
    main()
