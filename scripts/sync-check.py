"""Run the manual sync preview against isolated local, S3, or WebDAV storage."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import uuid

BIN = Path(__file__).resolve().parents[1] / "target/release"
AUTH = "example:synthetic"


def module(file):
    spec = importlib.util.spec_from_file_location(file, Path(__file__).with_name(file + ".py"))
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


def call(*cmd, code=None):
    proc = subprocess.run(cmd, capture_output=True, env={"PFS_STORAGE_AUTH": AUTH}, timeout=60)
    assert proc.returncode == (1 if code else 0), (cmd, proc.stdout, proc.stderr)
    out = json.loads(proc.stderr if code else proc.stdout)
    if code is not None:
        assert out["code"] == code, out
    return out


def write(root, name, data):
    path = root / name
    path.write_text(json.dumps(data, ensure_ascii=False), encoding="utf8")
    return path


def execute(root, endpoint, plugin, faults=None):
    writer_dir, client_dir = [root / path for path in ("writer", "client")]
    writer, client, restored, wrong = [
        [BIN / "pfs", "sync-preview", "--journal", path]
        for path in (writer_dir, client_dir, root / "restored", root / "wrong")
    ]
    key, other_key = [root / path for path in ("sync.key", "wrong.key")]
    call(*writer, "keygen", key)
    call(*writer, "keygen", other_key)
    assert key.stat().st_mode & 0o777 == 0o600
    file, top, a, b, other = [str(uuid.uuid4()) for _ in range(5)]
    names = (
        (file, top, "带有私人名称的源文件.jpg", False),
        (top, None, "专用空间", True), (a, top, "A", True),
        (b, top, "B", True), (other, b, "CAFÉ.jpg", False),
    )
    entries = write(root, "entries.json", [
        dict(id=i, parent=parent, name=name, directory=directory, name_rev=0, parent_rev=0)
        for i, parent, name, directory in names
    ])
    initial = call(*writer, "bootstrap", entries)
    assert initial["state"] == "active"
    assert initial["position"]["seq"] == initial["verified"]["seq"] == 0
    anchor = write(root, "anchor.json", initial["verified"])
    binding = write(root, "binding.json", {
        "instance": "sync-" + plugin, "plugin": ("s3" if plugin == "faults" else plugin),
        "root": endpoint, "prefix": "test", "region": "us-east-1",
    })
    transport = [BIN / "pfs-storage", "--binding", binding]

    def ship(name, expected, src=None):
        src = src or root / (name + ".box")
        state = root / ("transfer-" + name)
        command = [*transport, "sync-package-put", src, "--state", state, "--allow-test-writes"]
        assert hashlib.sha256(src.read_bytes()).hexdigest() == expected
        if faults is not None and name == "commits":
            faults.mode = "sync-uncertain"
            call(*command, code="WRITE_UNKNOWN")
            assert call(*writer, "receipt", offline["op_id"])["terminal"] is None
            assert call(*writer, "status")["verified"]["seq"] == 0
            faults.mode = ""
            assert not call(*command)["attempted_write"]
        else:
            assert call(*command)["attempted_write"]
        report = call(*command)
        assert report["ciphertext_verified"] and not report["attempted_write"]
        assert report["package"] == expected
        dest = root / (name + ".download")
        assert call(*transport, "sync-package-get", expected, dest)["ciphertext_verified"]
        assert src.read_bytes() == dest.read_bytes()
        if faults is not None and name == "commits":
            object_key = "test/sync-v1/" + expected + ".bin"
            good = faults.data[object_key]
            faults.data[object_key] = good[:-1] + bytes([good[-1] ^ 1])
            call(*transport, "sync-package-get", expected, root / "bad-download",
                 code="SYNC_PACKAGE_DIGEST_MISMATCH")
            assert not (root / "bad-download").exists()
            faults.data[object_key] = good
        return dest, state

    genesis_package = call(*writer, "export-genesis", key, root / "genesis.box")
    assert genesis_package["pin"] == initial["verified"]
    downloaded_genesis, genesis_state = ship("genesis", genesis_package["package"])
    assert names[0][2].encode() not in downloaded_genesis.read_bytes()
    call(*client, "join", other_key, downloaded_genesis, anchor, code="SYNC_PACKAGE_AUTH_FAILED")
    status = call(*client, "join", key, downloaded_genesis, anchor)
    assert status["state"] == "follower" and status["local"] != initial["local"]
    assert call(*wrong, "join", key, downloaded_genesis, anchor)["state"] == "follower"

    def request(device, version, kind="entry.reparent", **kwargs):
        fields = dict(command_schema=2, payload_schema=2, entity="entry", kind=kind,
                      entity_id=file, space_id=initial["space_id"], op_id=str(uuid.uuid4()),
                      actor_device=device, **kwargs)
        if kind == "entry.reparent":
            fields["expected_parent_rev"] = version
        return fields

    def queue(host, req, name):
        m = write(root, name + ".json", req)
        queued = call(*host, "enqueue", m)
        assert queued["disposition"] == "pending_publish" and queued["terminal"] is None
        sealed = call(*host, "export-request", key, req["op_id"], root / (name + ".box"))
        dest, _ = ship(name, sealed["package"])
        return [key, dest, "--package", sealed["package"]]

    offline = request(status["local"]["device"], 0, payload={"parent_entry_id": b})
    offline_args = queue(client, offline, "offline")
    page = call(*client, "pending", "--limit", "1")
    assert page["items"][0][1]["request"] == offline
    assert not call(*client, "pending", "--after", str(page["cursor"]))["items"]
    assert call(*client, "entry", file)["parent"] == top
    first = request(initial["local"]["device"], 0, payload={"parent_entry_id": a})
    first_args = queue(writer, first, "first")
    call(*wrong, "adjudicate", *first_args, code="NOT_DESIGNATED_PUBLISHER")
    mismatched = [*first_args[:-1], "f" * 64]
    call(*writer, "adjudicate", *mismatched, code="SYNC_PACKAGE_DIGEST_MISMATCH")
    first_receipt = call(*writer, "adjudicate", *first_args)
    assert first_receipt["terminal"] is None and first_receipt["disposition"] == "pending_publish"

    if faults is not None:
        # Cross-process hard exit inside the journal's SQLite write transaction.
        import sqlite3
        with sqlite3.connect(writer_dir / "sync.sqlite") as db:
            db.execute("""CREATE TRIGGER crash_before_high_water BEFORE UPDATE OF
                head_seq ON publisher_state WHEN NEW.head_seq=2 BEGIN
                SELECT randomblob(25000000) WHERE (WITH RECURSIVE
                spin(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM spin WHERE x<100000000)
                SELECT max(x) FROM spin)>0;
                END""")
        proc = subprocess.Popen([*writer, "adjudicate", *offline_args], stdout=subprocess.PIPE)
        try:
            import time
            with sqlite3.connect(writer_dir / "sync.sqlite", timeout=0) as gate:
                for _ in range(200):
                    try:
                        gate.execute("BEGIN IMMEDIATE")
                    except sqlite3.OperationalError as err:
                        assert err.sqlite_errorcode == sqlite3.SQLITE_BUSY, err
                        break
                    else:
                        gate.rollback()
                        time.sleep(.01)
                else:
                    raise AssertionError("failed to establish that the SQLite write transaction started")
            guard = subprocess.run([*writer, "status"], capture_output=True, timeout=4)
            assert guard.returncode == 1 and json.loads(guard.stderr)["code"] == "SYNC_JOURNAL_BUSY"
        finally:
            proc.kill()
            proc.communicate(timeout=5)
        assert proc.returncode == -9
        assert call(*writer, "status")["position"]["seq"] == 1
        with sqlite3.connect(writer_dir / "sync.sqlite") as db:
            assert db.execute("SELECT count(*) FROM sync_commits").fetchone()[0] == 1
            db.execute("DROP TRIGGER crash_before_high_water")

    pending = call(*writer, "adjudicate", *offline_args)
    assert call(*writer, "adjudicate", *offline_args) == pending
    assert pending["terminal"] is None
    call(*writer, "entry", file, code="UNVERIFIED_VIEW")
    next_file = write(root, "next.json", call(*client, "handoff-identity"))
    call(*writer, "stop", anchor, next_file, code="UNEXPORTED_COMMITS")
    exported = call(*writer, "export-commits", key, anchor, root / "commits.box")
    assert exported["count"] == 2 and not exported["verified_locally"]
    commits_bundle, _ = ship("commits", exported["package"])
    if plugin == "local":
        alias = write(root, "binding-new.json", {
            "instance": "changed", "plugin": "local", "root": endpoint, "prefix": "test",
        })
        call(BIN / "pfs-storage", "--binding", alias, "sync-package-put",
             root / "genesis.box", "--state", genesis_state, "--allow-test-writes",
             code="TRANSFER_BINDING_CHANGED")
    assert call(*client, "receipt", offline["op_id"])["terminal"] is None
    call(*client, "apply", key, commits_bundle, anchor, code="COMMIT_PIN_MISMATCH")
    tip = write(root, "tip.json", exported["tip"])
    assert call(*client, "apply", key, commits_bundle, tip)["verified"] == exported["tip"]
    assert call(*writer, "confirm", tip)["verified"] == exported["tip"]
    receipt = call(*client, "receipt", offline["op_id"])
    assert receipt["disposition"] == "conflict" and receipt["request"] == offline
    assert receipt["terminal"]["code"] == "PARENT_REV_CONFLICT"
    assert receipt["terminal"]["current"]["parent"] == a
    assert not call(*client, "pending")["items"]

    handoff = call(*writer, "stop", tip, next_file)
    assert call(*writer, "stop", tip, next_file) == handoff
    assert call(*writer, "status")["state"] == "stopped"
    handoff_tip = write(root, "handoff-tip.json", handoff["tip"])
    call(*client, "activate", handoff_tip, code="NOT_DESIGNATED_PUBLISHER")
    seal = call(*writer, "export-commits", key, tip, root / "handoff.box")
    handoff_bundle, _ = ship("handoff", seal["package"])
    call(*writer, "confirm", handoff_tip)
    for host in (client, wrong):
        if host == wrong:
            call(*host, "apply", key, commits_bundle, tip)
        call(*host, "apply", key, handoff_bundle, handoff_tip)
    call(*wrong, "activate", handoff_tip, code="NOT_DESIGNATED_PUBLISHER")
    assert call(*client, "activate", handoff_tip)["state"] == "active"
    assert call(*client, "activate", handoff_tip)["state"] == "active"
    updated = request(status["local"]["device"], 1, payload={"parent_entry_id": b})
    update_args = queue(client, updated, "update")
    call(*writer, "adjudicate", *update_args, code="NOT_DESIGNATED_PUBLISHER")
    assert call(*client, "adjudicate", *offline_args)["disposition"] == "conflict"
    assert call(*client, "adjudicate", *update_args)["terminal"] is None
    seal = call(*client, "export-commits", key, handoff_tip, root / "update-commit.box")
    update_bundle, _ = ship("update-commit", seal["package"])
    assert seal["tip"]["seq"] == 4
    assert seal["tip"]["epoch"] != exported["tip"]["epoch"]
    last = write(root, "last.json", seal["tip"])
    replay_manifest = root / "replay.json"
    older_manifest = root / "older-replay.json"
    replay_packages = (commits_bundle, handoff_bundle, update_bundle)
    call(*client, "build-replay", key, last, replay_manifest, *replay_packages,
         code="UNVERIFIED_REPLAY_TIP")
    assert not replay_manifest.exists()
    call(*client, "confirm", last)
    call(*client, "build-replay", key, last, replay_manifest, commits_bundle, update_bundle,
         code="COMMIT_BATCH_DISCONTINUITY")
    replay = call(*client, "build-replay", key, last, replay_manifest, *replay_packages)
    assert replay["tip"] == seal["tip"] and replay["segments"] == 3
    assert replay["manifest_sha256"] == hashlib.sha256(replay_manifest.read_bytes()).hexdigest()
    old_replay = call(*client, "build-replay", key, tip, older_manifest, commits_bundle)
    manifest_args = [key, replay_manifest, "--manifest-sha256", replay["manifest_sha256"]]
    old_manifest_args = [key, older_manifest, "--manifest-sha256", old_replay["manifest_sha256"]]
    # A failure in the last segment leaves even the first segment unapplied.
    collision = [BIN / "pfs", "sync-preview", "--journal", root / "collision"]
    cx = call(*collision, "join", key, downloaded_genesis, anchor)
    collision_request = {**updated, "actor_device": cx["local"]["device"]}
    collision_file = write(root, "collision-request.json", collision_request)
    call(*collision, "enqueue", collision_file)
    call(*collision, "apply-replay", *manifest_args, *replay_packages, code="OP_ID_DIGEST_CONFLICT")
    assert call(*collision, "status")["position"] == initial["position"]
    assert call(*collision, "entry", file)["parent"] == top
    call(*collision, "receipt", first["op_id"], code="MISSING_RECEIPT")
    assert call(*collision, "receipt", updated["op_id"])["request"] == collision_request
    call(*writer, "apply", key, update_bundle, last)
    call(*writer, "confirm", last, code="NOT_DESIGNATED_PUBLISHER")
    call(*writer, "apply", key, commits_bundle, tip)
    assert call(*writer, "status")["verified"] == seal["tip"]
    assert call(*writer, "entry", file) == call(*client, "entry", file)

    # Recover the entire preview catalog and original receipts without the writers.
    shutil.copytree(client_dir, root / "copied-client")
    call(BIN / "pfs", "sync-preview", "--journal", root / "copied-client",
         "status", code="JOURNAL_LOCATION_CHANGED")
    writer_dir.rename(root / "detached-writer")
    client_dir.rename(root / "detached-client")
    call(*restored, "join", key, downloaded_genesis, anchor)
    tampered_manifest = root / "tampered-manifest.json"
    tampered_manifest.write_bytes(replay_manifest.read_bytes() + b"\n")
    call(*restored, "apply-replay", key, tampered_manifest, "--manifest-sha256",
         replay["manifest_sha256"], *replay_packages, code="REPLAY_MANIFEST_PIN_MISMATCH")
    call(*restored, "apply-replay", *manifest_args, *replay_packages[:2],
         code="REPLAY_PACKAGE_COUNT_MISMATCH")
    bad_final = root / "tampered-commit.box"
    raw = update_bundle.read_bytes()
    bad_final.write_bytes(raw[:-1] + bytes([raw[-1] ^ 1]))
    call(*restored, "apply-replay", *manifest_args, commits_bundle, handoff_bundle, bad_final,
         code="SYNC_PACKAGE_DIGEST_MISMATCH")
    assert call(*restored, "status")["verified"] == initial["verified"]
    assert call(*restored, "entry", file)["parent"] == top
    assert call(*restored, "evidence") == []
    assert call(*restored, "apply-replay", *manifest_args, *replay_packages)["verified"] == seal["tip"]
    assert call(*restored, "apply-replay", *manifest_args, *replay_packages)["verified"] == seal["tip"]
    assert call(*restored, "entry", file)["parent"] == b
    assert call(*restored, "receipt", updated["op_id"])["disposition"] == "committed_remote"
    assert call(*restored, "receipt", offline["op_id"])["terminal"] == receipt["terminal"]
    assert call(*restored, "apply-replay", *old_manifest_args, commits_bundle)["verified"] == seal["tip"]
    call(*restored, "apply-replay", *old_manifest_args, "--current", commits_bundle,
         code="COMMIT_ROLLBACK")
    assert call(*restored, "status")["state"] == "needs_review"
    assert call(*restored, "status")["verified"] == seal["tip"]
    assert call(*restored, "evidence")[0]["reason"] == "COMMIT_ROLLBACK"
    print(f"PASS {plugin}: private packages, durable receipts, handoff, atomic pinned replay, rollback and independent journal recovery")


def main():
    global BIN
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("backend", choices=["local", "s3", "webdav", "faults"])
    p.add_argument("--minio", type=Path)
    p.add_argument("--bins", type=Path, default=BIN)
    args = p.parse_args()
    BIN = args.bins.resolve()
    with tempfile.TemporaryDirectory(prefix="pfs-sync-check-") as directory:
        root = Path(directory)
        for name in ("probe", "sync-v1"):
            (root / "bucket/test" / name).mkdir(parents=True)
        if args.backend == "local":
            execute(root, str(root / "bucket"), args.backend)
        elif args.backend == "faults":
            lab = module("storage-faults")
            with lab.Endpoint() as endpoint:
                server = threading.Thread(target=endpoint.serve_forever, daemon=True)
                server.start()
                try:
                    execute(root, f"http://127.0.0.1:{endpoint.server_port}/bucket/",
                            args.backend, endpoint)
                finally:
                    endpoint.shutdown()
                    server.join()
        else:
            with module("storage-lab").serve(args.backend, root, args.minio) as endpoint:
                execute(root, endpoint, args.backend)


if __name__ == "__main__":
    main()
