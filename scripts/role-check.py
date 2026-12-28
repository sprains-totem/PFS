"""Run recovery-role migration on synthetic data and loopback services."""
import argparse
import contextlib
import importlib.util
import json
import os
import shutil
import signal
import subprocess
import tempfile
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
BIN = HERE.parent / "target/release"
AUTH = {"PFS_STORAGE_AUTH": "example:synthetic", "PFS_STORAGE_DEST_AUTH": "example:synthetic"}
TEST_WRITES = "--allow-test-writes"


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run(*argv, code=0, env=None):
    p = subprocess.run(argv, capture_output=True, env=env or {}, timeout=100)
    assert p.returncode == code, (argv, p.returncode, p.stdout[:500], p.stderr[:500])
    return json.loads(p.stdout or p.stderr)


def private(path):
    path.mkdir(mode=0o700)
    return path


def binding(path, name, plugin, root, prefix=""):
    path.write_text(json.dumps({"instance": name, "plugin": plugin, "root": str(root),
                               "prefix": prefix, "region": "us-east-1"}))
    return path


class Rehearsal:
    def __init__(self, root, source, destination, env=None):
        self.root, self.source, self.destination, self.env = root, source, destination, env
        self.key, self.role_home = root/"key", root/"role"
        self.src = private(root/"original")
        self.vault = private(root/"vault")
        self.home = root/"catalog"
        self.known = root/"known.json"
        self.payload = bytes(range(251)) * 1000
        (self.src/"历史.bin").write_bytes(self.payload)
        os.link(self.src/"历史.bin", self.src/"alias")
        (self.src/"state.txt").write_bytes(b"first")
        self.source_id = self.pfs("add", self.src)["root"]
        self.pfs("vault-init", self.vault, self.key)
        for name, dynamic in (("收藏", False), ("规则", True)):
            proposal = self.pfs("preview", json.dumps({"op": "save", "dynamic": dynamic,
                                                        "name": name, "filter": {"kind": "图片"}}))
            self.pfs("commit", proposal["plan"])
        self.a = self.pfs("capture", self.source_id, self.vault, self.key)["point"]
        assert self.old("publish", self.vault, self.key, self.a, "--initialize", TEST_WRITES)["verified"]
        self.b = self.capture(b"second")
        assert self.old("publish", self.vault, self.key, self.b, TEST_WRITES)["verified"]
        self.c = self.capture(b"third")
        self.d = self.capture(b"fourth")
        self.known.write_text(json.dumps([self.a, self.b]))

    def pfs(self, *argv):
        return run(BIN/"pfs", "--home", self.home, *argv)

    def capture(self, payload):
        (self.src/"state.txt").write_bytes(payload)
        self.pfs("scan")
        return self.pfs("capture", self.source_id, self.vault, self.key)["point"]

    def cmd(self, cfg, *argv):
        return [BIN/"pfs-storage", "--binding", cfg, *argv]

    def stores(self, cfg, *argv, code=0):
        return run(*self.cmd(cfg, *argv), code=code, env=self.env)

    def old(self, *argv, code=0):
        return self.stores(self.source, *argv, code=code)

    def new(self, *argv, code=0):
        return self.stores(self.destination, *argv, code=code)

    def status(self):
        return run(BIN/"pfs-storage", "role-status", "--role-home", self.role_home)

    def adopt(self, code=0):
        return self.old("role-adopt", "--role-home", self.role_home, "--key", self.key,
                        "--points-file", self.known, TEST_WRITES, code=code)

    def role_publish(self, cfg, point, code=0, home=None):
        return self.stores(cfg, "role-publish", "--role-home", home or self.role_home,
                           self.vault, self.key, point, TEST_WRITES, code=code)

    def copy_args(self):
        return self.cmd(self.source, "role-copy", "--role-home", self.role_home,
                        "--destination", self.destination, "--key", self.key, TEST_WRITES)

    def cut_args(self, name):
        return self.cmd(self.source, "role-cutover", "--role-home", self.role_home,
                        "--destination", self.destination, "--key", self.key,
                        "--trial-point", self.b, "--trial-encrypted", private(self.root/f"{name}-encrypted"),
                        "--trial-output", private(self.root/f"{name}-export"), TEST_WRITES)

    def cancel(self, code=0):
        return self.old("role-cancel", "--role-home", self.role_home, "--key", self.key, code=code)

    def pin(self, cfg, point, name):
        pin = self.root/(name + ".pin")
        assert self.stores(cfg, "role-pin", "--role-home", self.role_home, point, pin)["pin_exported"]
        return pin

    def detached_recovery(self, cfg, point, pin, name, payload):
        encrypted = private(self.root/f"{name}-read")
        assert self.stores(cfg, "fetch", encrypted, self.key, point, "--recovery-pin", pin)["verified"]
        output = private(self.root/f"{name}-files")
        restored = run(BIN/"pfs-restore", "--vault", encrypted, "--key", self.key, "export", point, output)
        assert restored["verified"] and restored["links"] == 1
        assert (output/"files/alias").stat().st_ino == (output/"files/历史.bin").stat().st_ino
        assert (output/"files/历史.bin").read_bytes() == self.payload
        assert (output/"files/state.txt").read_bytes() == payload
        return json.loads((output/"pfs-catalog.json").read_bytes())


def kill_waiting(args, server):
    server.held_write.clear()
    server.release_write.clear()
    server.finished_write.clear()
    p = subprocess.Popen(args, env={}, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert server.held_write.wait(20), (args, p.poll())
        busy = run(BIN/"pfs-storage", "role-status", "--role-home",
                   args[args.index("--role-home") + 1], code=1)
        assert busy["code"] == "ROLE_BUSY" and busy["retryable"], busy
        p.kill()
        assert p.wait(timeout=10) == -signal.SIGKILL
    finally:
        if p.poll() is None:
            p.kill()
        p.communicate(timeout=10)


def fault_run(root):
    module = load("storage-faults")
    with module.Endpoint() as endpoint:
        thread = threading.Thread(target=endpoint.serve_forever)
        thread.start()
        try:
            url = f"http://127.0.0.1:{endpoint.server_port}/bucket/"
            a = binding(root/"a.json", "source", "s3", url, "a")
            b = binding(root/"b.json", "target", "s3", url, "b")
            abandoned = binding(root/"abandoned.json", "abandoned", "s3", url, "abandoned")
            r = Rehearsal(root, a, b)
            r.known.write_text(json.dumps([r.a]))
            err = r.adopt(code=1)
            assert err["code"] == "REPLICA_POINT_SET_CHANGED", err
            r.known.write_text(json.dumps([r.a, r.b]))
            assert r.adopt()["phase"]["state"] == "active"
            before = (r.role_home/"role.json").read_bytes()
            clone = root/"clone"
            shutil.copytree(r.role_home, clone)
            assert r.role_publish(a, r.c, code=1, home=clone)["code"] == "ROLE_DIRECTORY_CHANGED"
            assert r.old("publish", r.vault, r.key, r.c, TEST_WRITES, code=1)["code"] == "ROLE_REQUIRED"
            assert r.old("fetch", private(root/"missing-pin"), r.key, r.a, code=1)["code"] == "RECOVERY_PIN_REQUIRED"
            assert r.old("sync-package-put", root/"nonexistent", "--state", root/"unused",
                         TEST_WRITES, code=1)["code"] == "ROLE_REQUIRED"

            # Cancel before fencing the old source. The target remains intact and
            # cannot publish. A different empty destination can be chosen.
            r.destination = abandoned
            assert run(*r.copy_args())["verified"]
            snapshot = {k: v for k, v in endpoint.data.items() if k.startswith("abandoned/")}
            assert r.cancel()["phase"]["state"] == "active"
            assert {k: v for k, v in endpoint.data.items() if k.startswith("abandoned/")} == snapshot
            assert r.role_publish(abandoned, r.c, code=1)["code"] == "ROLE_BINDING_CHANGED"
            r.destination = b

            endpoint.mode = "hold-object"
            try:
                kill_waiting(r.copy_args(), endpoint)
            finally:
                endpoint.release_write.set()
            endpoint.mode = ""
            assert r.status()["phase"]["state"] == "copying"
            assert "b/replica.intent.json" in endpoint.data and "b/replica.complete.json" not in endpoint.data
            assert r.role_publish(a, r.c, code=1)["code"] == "ROLE_PAUSED"
            assert r.role_publish(b, r.c, code=1)["code"] == "ROLE_BINDING_CHANGED"
            err = run(*r.cut_args("incomplete"), code=1)
            assert err["code"] == "INCOMPLETE_REPLICA", err
            assert run(*r.copy_args())["verified"]
            manifest_key = f"b/points/{r.a}.bin"
            object_key = next(k for k in endpoint.data if k.startswith("b/objects/"))
            for name, key in (("ciphertext", object_key), ("manifest", manifest_key)):
                original = endpoint.data[key]
                endpoint.data[key] = original[:-1] + bytes([original[-1] ^ 1])
                run(*r.cut_args("bad-" + name), code=1)
                assert r.status()["active"] == "source"
                assert "a/pfs.retired-owner.json" not in endpoint.data
                endpoint.data[key] = original

            endpoint.mode = "hold-retire"
            try:
                kill_waiting(r.cut_args("killed"), endpoint)
                assert "a/pfs.retired-owner.json" not in endpoint.data
                assert r.status()["phase"]["state"] == "sealing"
                # The provider has not applied the request yet. That does not
                # allow cancellation or a write to either endpoint.
                assert r.cancel(code=1)["code"] == "ROLE_CUTOVER_PENDING"
                assert r.role_publish(a, r.c, code=1)["code"] == "ROLE_PAUSED"
                assert r.role_publish(b, r.c, code=1)["code"] == "ROLE_BINDING_CHANGED"
            finally:
                endpoint.release_write.set()
            assert endpoint.finished_write.wait(10)
            endpoint.mode = ""
            after = run(*r.cut_args("retry"))
            assert after["verified"] and after["trial"]["links"] == 1
            assert after["active"] == "target" and after["retired"] == ["source"]
            assert r.role_publish(a, r.c, code=1)["code"] == "ROLE_BINDING_CHANGED"

            latest = (r.role_home/"role.json").read_bytes()
            # An older state restored into the very same directory is detected
            # by the old store's irreversible marker, despite matching inode.
            (r.role_home/"role.json").write_bytes(before)
            assert r.role_publish(a, r.c, code=1)["code"] == "ROLE_SOURCE_RETIRED"
            assert run(*r.copy_args(), code=1)["code"] == "ROLE_SOURCE_RETIRED"
            (r.role_home/"role.json").write_bytes(latest)
            assert r.new("publish", r.vault, r.key, r.c, TEST_WRITES, code=1)["code"] == "READ_ONLY_REPLICA"
            flags = {k: v for k, v in endpoint.data.items() if k.startswith("b/replica.")}
            endpoint.mode = "commit-uncertain"
            failed = r.role_publish(b, r.c, code=2)
            assert failed["stage"] == "manifest" and failed["error"] == "WRITE_UNKNOWN", failed
            assert r.status()["phase"]["point"] == r.c
            assert r.role_publish(b, r.d, code=1)["code"] == "ROLE_PUBLICATION_PENDING"
            assert r.new("role-pin", "--role-home", r.role_home, r.c, root/"too-early",
                         code=1)["code"] == "ROLE_POINT_UNKNOWN"
            endpoint.mode = ""
            assert r.role_publish(b, r.c)["created"] == 0
            assert {k: v for k, v in endpoint.data.items() if k.startswith("b/replica.")} == flags
            assert r.old("role-pin", "--role-home", r.role_home, r.c, root/"no-old",
                         code=1)["code"] == "ROLE_POINT_UNKNOWN"
            oldest = r.pin(a, r.a, "oldest")
            current = r.pin(b, r.c, "current")
            # A pin for a later point must require the inherited flags. It
            # cannot silently turn a stripped target into an ordinary vault.
            for k in flags:
                endpoint.data.pop(k)
            assert r.new("fetch", private(root/"no-seal"), r.key, r.c,
                         "--recovery-pin", current, code=1)["code"] == "ROLE_SEAL_CHANGED"
            endpoint.data.update(flags)
            old = r.detached_recovery(a, r.a, oldest, "old", b"first")
            new = r.detached_recovery(b, r.c, current, "new", b"third")
            assert new["parent"] == r.b and old["catalog"]["sets"] == new["catalog"]["sets"]

            # A second migration copies points appended after the first seal.
            c = binding(root/"c.json", "third", "s3", url, "c")
            r.source, r.destination = b, c
            assert run(*r.copy_args())["points"] == 3
            assert run(*r.cut_args("second-cut"))["active"] == "third"
            assert r.role_publish(c, r.d)["verified"]
            r.detached_recovery(c, r.d, r.pin(c, r.d, "fourth"), "second-new", b"fourth")
            print("PASS partial copy, corrupt destination, pending seal after SIGKILL, rollback fence,"
                  " lost publication response, second live migration", flush=True)
        finally:
            endpoint.release_write.set()
            endpoint.shutdown()
            thread.join()


def real_run(root, plugins, minio):
    service = load("storage-lab")
    prefix = "witness"
    with contextlib.ExitStack() as old_stack, contextlib.ExitStack() as new_stack:
        configs = []
        for name, plugin, stack in zip(("source", "target"), plugins, (old_stack, new_stack)):
            service_root = private(root/name)
            for folder in ("probe", "objects", "points"):
                (service_root/"bucket"/prefix/folder).mkdir(parents=True)
            endpoint = stack.enter_context(service.serve(plugin, service_root, minio))
            configs.append(binding(root/f"{name}.json", name, plugin, endpoint, prefix))
        a, b = configs
        r = Rehearsal(root, a, b, AUTH)
        assert r.adopt()["active"] == "source"
        assert run(*r.copy_args(), env=AUTH)["verified"]
        assert run(*r.cut_args("trial"), env=AUTH)["active"] == "target"
        assert (root/"trial-export/files/state.txt").read_bytes() == b"second"
        old_pin = r.pin(a, r.a, "retained")
        old = r.detached_recovery(a, r.a, old_pin, "retained", b"first")
        old_stack.close()
        # New publication no longer needs a connection to the old server.
        assert r.role_publish(b, r.c)["verified"]
        latest_pin = r.pin(b, r.c, "independent")
        header_pin = r.pin(b, r.a, "historical")
        for path in (r.src, r.vault, r.home, r.role_home):
            path.rename(root/(path.name+"-detached"))
        new = r.detached_recovery(b, r.c, latest_pin, "independent", b"third")
        first = r.detached_recovery(b, r.a, header_pin, "historical", b"first")
        assert first == old and new["parent"] == r.b and new["catalog"]["sets"] == old["catalog"]["sets"]
    print("PASS " + " -> ".join(plugins) + " with source service and all authoring state offline", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        fault_run(Path(tmp).resolve())
    if args.minio:
        for plugins in (("s3", "webdav"), ("webdav", "s3")):
            with tempfile.TemporaryDirectory() as tmp:
                real_run(Path(tmp).resolve(), plugins, args.minio.resolve())
