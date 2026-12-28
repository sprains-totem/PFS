"""Exercise the standalone Worker with synthetic data and an interrupted copy."""
from contextlib import contextmanager
import importlib.util
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
SOURCE_CREDENTIAL = "worker-test-source:source-fixture"
TARGET_CREDENTIAL = "worker-test-target:target-fixture"


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


faults = load("pfs_faults", "storage-faults.py")


class AuditedRequests(faults.Handler):
    def handle_one_request(self):
        self.server.observe = getattr(self.server, "observe", [])
        super().handle_one_request()

    def checked(self, dispatch):
        url = faults.urllib.parse.urlsplit(self.path)
        scope = self.key.split("/", 1)[0] or faults.urllib.parse.parse_qs(url.query)["prefix"][0].split("/")[0]
        # Record only the scope and auth result. Don't save the authorization header.
        expected = self.server.allowed.get(scope)
        authorization = self.headers.get("Authorization", "")
        passed = expected is not None and f"Credential={expected}/" in authorization
        self.server.observe.append((scope, self.command, passed))
        if passed:
            dispatch()
        else:
            self.send(403)

    def do_GET(self):
        self.checked(super().do_GET)

    def do_HEAD(self):
        self.checked(super().do_HEAD)

    def do_PUT(self):
        self.checked(super().do_PUT)


@contextmanager
def endpoint():
    class AuditedEndpoint(faults.Endpoint):
        def __init__(self):
            super().__init__()
            self.RequestHandlerClass = AuditedRequests
            self.observe = []
            self.allowed = {}

    with AuditedEndpoint() as srv:
        thread = threading.Thread(target=srv.serve_forever)
        thread.start()
        try:
            yield srv
        finally:
            srv.release_write.set()
            srv.shutdown()
            thread.join()


def run(*args, env=None, code=0):
    child = subprocess.run(args, env=env or {}, capture_output=True, timeout=45)
    assert child.returncode == code, (args[-1], child.returncode, child.stderr, child.stdout)
    assert (child.stderr if code == 1 else child.stdout) and not (
        child.stdout if code == 1 else child.stderr
    ), child
    return json.loads(child.stdout or child.stderr)


def binding(path, instance, root, plugin="local", prefix="", revision=0):
    value = {"instance": instance, "plugin": plugin, "root": str(root),
             "prefix": prefix, "binding_rev": revision}
    if plugin == "s3":
        value["region"] = "us-east-1"
    path.write_text(json.dumps(value))
    return path


def prepare(root):
    src, vault, key = (root / f for f in ("files", "vault", "recovery.pfskey"))
    src.mkdir()
    vault.mkdir()
    (src / "sample.txt").write_text("Worker fixture\n")
    (src / "empty.bin").touch()
    pfs = [BIN / "pfs", "--home", root / "catalog"]
    source = run(*pfs, "add", src)["root"]
    run(*pfs, "vault-init", vault, key)
    point = run(*pfs, "capture", source, vault, key)["point"]
    points = root / "points.json"
    points.write_text(json.dumps([point]))
    standalone = root / "independent"
    standalone.mkdir()
    worker = Path(shutil.copy2(BIN / "pfs-worker", standalone))
    return src, vault, key, point, points, worker


def prepare_plan(source, target, point, vault, key, points, plan, env):
    pfs_storage = (BIN / "pfs-storage", "--binding", source)
    assert run(*pfs_storage, "publish", vault, key, point, "--initialize",
               "--allow-test-writes", env=env)["verified"]
    pin = run(*pfs_storage, "replica-plan", "--destination", target, "--key", key,
              "--points-file", points, "--plan", plan, env=env)["plan"]
    assert pin == hashlib.sha256(plan.read_bytes()).hexdigest()
    return ("--plan", plan, "--plan-sha256", pin, "--key", key)


def faults_check(root):
    src, vault, key, point, points, worker = prepare(root)
    source_contents = {p.name: p.read_bytes() for p in src.iterdir()}
    with endpoint() as srv:
        srv.allowed.update(source="worker-test-source", target="worker-test-target")
        base_url = f"http://127.0.0.1:{srv.server_port}/bucket/"
        source = binding(root / "source.json", "primary", base_url, "s3", "source")
        target = binding(root / "target.json", "copy", base_url, "s3", "target")
        moved = binding(root / "moved.json", "copy", base_url, "s3", "elsewhere")
        env = {"PFS_STORAGE_AUTH": SOURCE_CREDENTIAL, "PFS_STORAGE_DEST_AUTH": TARGET_CREDENTIAL}
        plan = root / "plan.json"
        pin = prepare_plan(source, target, point, vault, key, points, plan, env)
        state = root / "state"
        verify = [worker, "replica-verify", "--destination", target, *pin]

        def copy_command(destination=target, flags=("--allow-test-writes",), pinned=pin):
            return [worker, "replica-copy", "--source", source, "--destination", destination,
                    "--state", state, *pinned, *flags]

        srv.observe.clear()
        assert run(*copy_command(flags=()), env=env, code=1)["code"] == "ACTIVE_CONSENT_REQUIRED"
        assert run(*copy_command(), code=1)["code"] == "WORKER_CREDENTIAL_REQUIRED"
        assert run(*copy_command(moved), env=env, code=1)["code"] == "REPLICA_BINDING_CHANGED"
        assert run(*verify[:3], moved, *pin, env=env, code=1)["code"] == "REPLICA_BINDING_CHANGED"
        wrong_pin = (*pin[:3], "0" * 64, *pin[4:])
        assert run(*copy_command(pinned=wrong_pin), env=env, code=1)["code"] == "WORKER_PLAN_CHANGED"
        assert not srv.observe and not state.exists()

        srv.mode = "hold-object"
        process = subprocess.Popen(copy_command(), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            assert srv.held_write.wait(15), process.poll()
            same_job = run(*copy_command(), env=env, code=1)
            assert same_job["code"] == "REPLICA_BUSY" and same_job["retryable"]
            process.kill()
        finally:
            srv.release_write.set()
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=10)
        assert process.returncode == -9
        srv.mode = ""
        saved_flags = set(srv.data)
        saved_objects = {k for k in saved_flags if k.startswith("target/objects/")}
        assert len(saved_objects) == 1 and "target/replica.complete.json" not in saved_flags
        assert len(list(state.glob("*.json"))) > 1
        assert run(*verify, env=env, code=1)["code"] == "INCOMPLETE_REPLICA"

        # A timer wake with revoked credentials preserves evidence and cannot
        # advance the job. A later wake may use rotated valid credentials.
        srv.allowed["target"] = None
        revoked = run(*copy_command(), env=env, code=1)
        assert revoked["code"] == "PERMISSION_REQUIRED" and set(srv.data) == saved_flags
        srv.allowed["target"] = "worker-rotated"
        env["PFS_STORAGE_DEST_AUTH"] = "worker-rotated:rotated-fixture"
        binding(target, "copy", base_url, "s3", "target", revision=1)
        srv.observe.clear()
        report = run(*copy_command(), env=env)
        assert report["verified"] and report["plan"] == pin[3]
        assert all(ok for _, _, ok in srv.observe)
        assert all(srv.business_writes.count(obj) == 1 for obj in saved_objects)
        assert run(*copy_command(), env=env)["created"] == 0

        # Disable source requests. Verification must be truly independent and
        # must perform no writes; corrupted bytes must never report success.
        srv.allowed["source"] = None
        target_env = {"PFS_STORAGE_DEST_AUTH": env["PFS_STORAGE_DEST_AUTH"]}
        srv.observe.clear()
        assert run(*verify, env=target_env)["verified"]
        obj = next(iter(saved_objects))
        data = srv.data[obj]
        srv.data[obj] = data[:-1] + bytes([data[-1] ^ 1])
        failure = run(*verify, env=target_env, code=1)
        assert failure["code"] in ("CORRUPT_CIPHERTEXT", "INTEGRITY_FAILED", "CIPHERTEXT_MISMATCH"), failure
        srv.data[obj] = data
        assert srv.observe and all(scope == "target" and action in ("GET", "HEAD") and ok
                                   for scope, action, ok in srv.observe)
        for entry in state.glob("*.json"):
            contents = entry.read_bytes()
            assert all(cred.encode() not in contents for cred in (
                SOURCE_CREDENTIAL, TARGET_CREDENTIAL, env["PFS_STORAGE_DEST_AUTH"]
            ))
    assert {p.name: p.read_bytes() for p in src.iterdir()} == source_contents
    print("PASS audit: authorization, no request on rebind, SIGKILL resume, same-job lock,"
          " credential revoke/rotate, source-independent verification and corruption")


def storage_check(root, plugin, minio=None):
    _, vault, key, point, points, worker = prepare(root)
    source_root, target_root = root / "published", root / "target"
    source_root.mkdir()
    target_root.mkdir()
    source = binding(root / "source.json", "primary", source_root)
    if plugin == "local":
        @contextmanager
        def serve():
            yield str(target_root), {}
    else:
        lab = load("pfs_services", "storage-lab.py")
        for directory in ("probe", "objects", "points"):
            (target_root / "bucket/worker" / directory).mkdir(parents=True)

        @contextmanager
        def serve():
            with lab.serve(plugin, target_root, minio) as url:
                yield url, {"PFS_STORAGE_DEST_AUTH": lab.AUTH}

    target = root / "target.json"
    state = root / "state"
    with serve() as (target_url, env):
        binding(target, "copy", target_url, plugin, "" if plugin == "local" else "worker")
        pin = prepare_plan(source, target, point, vault, key, points, root / "plan.json", env)
        copy = (worker, "replica-copy", "--source", source, "--destination", target, "--state", state,
                "--allow-test-writes", *pin)
        assert run(*copy, env=env)["verified"]
        assert run(*copy, env=env)["created"] == 0
        source_root.rename(source_root.with_name("offline"))
        assert run(worker, "replica-verify", "--destination", target, *pin, env=env)["verified"]
    print(f"PASS {plugin}: copy, repeated wake, and verification with source offline")


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", type=lambda p: Path(p).resolve())
    parser.add_argument("--webdav", action="store_true")
    parser.add_argument("--case", action="append", choices=("faults", "local", "s3", "webdav"),
                        help="Run only the selected cases. May be supplied more than once.")
    args = parser.parse_args()
    if args.case and "s3" in args.case and not args.minio:
        parser.error("--case s3 requires --minio")
    with tempfile.TemporaryDirectory() as tmp:
        cases = [("faults", faults_check), ("local", lambda p: storage_check(p, "local"))]
        if args.minio:
            cases.append(("s3", lambda p: storage_check(p, "s3", args.minio)))
        if args.webdav or (args.case and "webdav" in args.case):
            cases.append(("webdav", lambda p: storage_check(p, "webdav")))
        for name, check in cases:
            if args.case and name not in args.case:
                continue
            root = Path(tmp).resolve() / name
            root.mkdir()
            check(root)
