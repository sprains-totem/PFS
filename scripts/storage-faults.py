"""Focused S3 fault injection on 127.0.0.1. Uses synthetic ciphertext only."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from xml.sax.saxutils import escape
import json
import re
import subprocess
import tempfile
import signal
import threading
import urllib.parse

BIN = Path(__file__).resolve().parents[1] / "target/release"


class Endpoint(ThreadingHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.data = {}
        self.mode = ""
        self.business_writes = []
        self.held_write = threading.Event()
        self.release_write = threading.Event()
        self.finished_write = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    @property
    def key(self):
        return urllib.parse.urlsplit(self.path).path.removeprefix("/bucket/")

    def send(self, code, body=b"", length=None, **headers):
        self.send_response(code)
        self.send_header("Content-Length", str(len(body) if length is None else length))
        for key, value in headers.items():
            self.send_header(key.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_HEAD(self):
        if self.server.mode == "revoked":
            self.send(403)
        elif self.key not in self.server.data:
            self.send(404)
        else:
            self.send(200, length=len(self.server.data[self.key]), ETag='W/"synthetic"')

    def do_PUT(self):
        if self.server.mode == "revoked":
            self.send(403)
            return
        size = int(self.headers.get("Content-Length", 0))
        data = self.rfile.read(size)
        assert self.headers["If-None-Match"] == "*"
        if self.key in self.server.data and self.server.mode != "overwrites":
            self.send(412)
            return
        canary = "/probe/" in self.key or "/points/probe-" in self.key
        if self.server.mode == "before-complete" and self.key.endswith("/replica.complete.json"):
            self.close_connection = True
            return
        hold_retire = (self.server.mode == "hold-retire"
                       and self.key.endswith("/pfs.retired-owner.json"))
        if hold_retire:
            self.server.held_write.set()
            self.server.release_write.wait(15)
        self.server.data[self.key] = data
        if not canary:
            self.server.business_writes.append(self.key)
        if hold_retire:
            self.server.finished_write.set()
            self.close_connection = True
            return
        if self.server.mode == "objects-uncertain" and "/objects/" in self.key:
            self.close_connection = True
            return
        if self.server.mode == "sync-uncertain" and "/sync-v1/" in self.key and "/sync-v1/probe-" not in self.key:
            self.close_connection = True
            return
        if self.server.mode == "commit-uncertain" and "/points/" in self.key and not canary:
            self.close_connection = True
            return
        if self.server.mode == "hold-object" and "/objects/" in self.key:
            self.server.held_write.set()
            self.server.release_write.wait(15)
            self.close_connection = True
            return
        if self.server.mode == "seal-uncertain" and self.key.endswith("/replica.complete.json"):
            self.close_connection = True
            return
        self.send(201)

    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        args = urllib.parse.parse_qs(url.query)
        if args.get("list-type") == ["2"]:
            prefix = args["prefix"][0]
            max_items = int(args["max-keys"][0])
            cursor = int(args.get("continuation-token", ["0"])[0])
            items = sorted(k for k in self.server.data if k.startswith(prefix))
            page = items[cursor:cursor + max_items]
            more = cursor + max_items < len(items)
            out = "<ListBucketResult><IsTruncated>" + str(more).lower() + "</IsTruncated>"
            if more and self.server.mode != "missing-next":
                next_token = 1 if self.server.mode == "loop" else cursor + max_items
                out += f"<NextContinuationToken>{next_token}</NextContinuationToken>"
            out += "".join(f"<Contents><Key>{escape(k)}</Key></Contents>" for k in page)
            self.send(200, (out + "</ListBucketResult>").encode())
            return
        if self.key not in self.server.data:
            self.send(404)
            return
        if self.server.mode == "write-only":
            self.send(403)
            return
        data = self.server.data[self.key]
        rng = self.headers.get("Range")
        if rng and self.server.mode != "range-whole":
            off, end = map(int, re.fullmatch(r"bytes=(\d+)-(\d+)", rng).groups())
            start = off + (self.server.mode == "range-shift")
            self.send(206, data[off:end + 1], Content_Range=f"bytes {start}-{end}/{len(data)}")
            return
        self.send(200, data)


def result(*args, expected=0):
    proc = subprocess.run(args, env={}, capture_output=True, timeout=30)
    assert proc.returncode == expected, (args[0], args[-1], proc.returncode, proc.stderr[:200], proc.stdout[:300])
    return json.loads(proc.stdout or proc.stderr)


def tests(server, root):
    def binding(path, instance, prefix, rev=0):
        path.write_text(json.dumps({"instance": instance, "plugin": "s3", "region": "us-east-1",
                                    "root": f"http://127.0.0.1:{server.server_port}/bucket/",
                                    "prefix": prefix, "binding_rev": rev}))
        return [BIN/"pfs-storage", "--binding", path]

    src, vault, out = [root / n for n in ("src", "vault", "out")]
    for d in (src, vault, out):
        d.mkdir()
    (src/"one").write_bytes(b"synthetic" * 10000)
    (src/"zero").touch()
    key = root / "key"
    c = [BIN/"pfs", "--home", root/"db"]
    source = result(*c, "add", src)["root"]
    result(*c, "vault-init", vault, key)
    point = result(*c, "capture", source, vault, key)["point"]
    manifest = f"points/{point}.bin"

    def send(cmd, code):
        return result(*cmd, "publish", vault, key, point,
                      "--initialize", "--allow-test-writes", expected=code)

    for mode in ("overwrites", "missing-next", "loop", "write-only", "revoked"):
        server.mode = mode
        cmd = binding(root/"case.json", "case", mode)
        if mode == "revoked":
            assert send(cmd, 1)["error"] == "PERMISSION_REQUIRED"
            assert not server.business_writes
            continue
        report = send(cmd, 2)
        assert not report["verified"] and not report["attempted"]
        assert not server.business_writes
        if report["capabilities"]:
            assert report["capabilities"]["residual"]
            assert not report["capabilities"]["can_publish"]

    for mode in ("range-whole", "range-shift"):
        server.mode = mode
        cmd = binding(root/"case.json", "case", mode)
        report = result(*cmd, "probe", "--allow-test-writes")
        assert not report["range"] and report["can_publish"] and not report["delete"]

    cmd = binding(root/"instance-a.json", "target-a", "a")
    server.mode = "objects-uncertain"
    report = send(cmd, 2)
    assert report["stage"] == "objects" and report["error"] == "WRITE_UNKNOWN"
    assert manifest not in report["attempted"] and "a/"+manifest not in server.data

    server.mode = "commit-uncertain"
    report = send(cmd, 2)
    assert report["stage"] == "manifest" and report["error"] == "WRITE_UNKNOWN"
    assert manifest in report["attempted"] and "a/"+manifest in server.data
    server.mode = ""
    report = send(cmd, 0)
    assert report["verified"] and report["created"] == 0
    assert result(*cmd, "stat", manifest)["etag"] is None
    rotated = binding(root/"rotated.json", "target-a", "a", rev=1)
    assert send(rotated, 0)["created"] == 0
    writes = server.business_writes[:]
    moved = binding(root/"moved.json", "target-a", "elsewhere", rev=2)
    assert send(moved, 2)["error"] == "TRANSFER_BINDING_CHANGED"
    assert writes == server.business_writes
    assert not any(key.startswith("elsewhere/") for key in server.data)

    other = binding(root/"instance-b.json", "target-b", "b")
    assert result(*other, "fetch", out, key, point, expected=1)["error"] == "NOT_FOUND"
    assert not list(out.iterdir())
    obj = next(k for k in server.data if k.startswith("a/objects/"))
    saved = server.data[obj]
    server.data[obj] = b"\0" * len(saved)
    result(*cmd, "fetch", out, key, point, expected=1)
    assert not (out / manifest).exists()
    server.data[obj] = saved
    assert result(*cmd, "fetch", out, key, point)["verified"]
    print("PASS gates, pagination, wrong ranges, weak ETag, both uncertain writes, target isolation, corrupted fetch retry")
    (src / "one").write_bytes(b"second version")
    result(*c, "scan")
    second = result(*c, "capture", source, vault, key)["point"]
    result(*cmd, "publish", vault, key, second, "--allow-test-writes")
    target = root / "replica.json"
    dst = binding(target, "replica", "replica")
    known = root / "known.json"
    known.write_text(json.dumps([point]))
    plan = root / "plan.json"
    plan_cmd = [*cmd, "replica-plan", "--destination", target, "--points-file", known,
                "--key", key, "--plan", plan]
    assert result(*plan_cmd, expected=1)["error"] == "REPLICA_POINT_SET_CHANGED"
    known.write_text(json.dumps([point, second]))
    result(*plan_cmd)
    state = root / "state"
    copy = [*cmd, "replica-copy", "--destination", target, "--key", key,
            "--plan", plan, "--state", state, "--allow-test-writes"]
    verify = [*dst, "replica-verify", "--key", key, "--plan", plan]
    recv = root / "recv"
    recv.mkdir()
    fetch = [*dst, "fetch", recv, key, point, "--replica-plan", plan]
    # Real process termination after the Provider has accepted the object,
    # while its HTTP response is still blocked. The local journal must survive.
    server.mode = "hold-object"
    process = subprocess.Popen(copy, env={}, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert server.held_write.wait(15), process.poll()
        assert result(*copy, expected=1)["error"] == "REPLICA_BUSY"
        process.kill()
        assert process.wait(timeout=10) == -signal.SIGKILL
    finally:
        server.release_write.set()
        if process.poll() is None:
            process.kill()
            process.wait(timeout=10)
        process.communicate(timeout=10)
    assert "replica/replica.intent.json" in server.data
    assert "replica/replica.complete.json" not in server.data
    copied_key = next(k for k in server.data if k.startswith("replica/objects/"))
    evidence = [json.loads(f.read_bytes()) for f in state.glob("*.json")]
    assert any(e.get("key") == copied_key.removeprefix("replica/")
               and e["state"] == "may_dispatch" for e in evidence)
    assert result(*fetch, expected=1)["error"] == "INCOMPLETE_REPLICA"
    assert result(*verify, expected=1)["error"] == "INCOMPLETE_REPLICA"
    assert not list(recv.iterdir())

    dest_data = server.data[copied_key]
    server.data[copied_key] = dest_data[:-1] + bytes([dest_data[-1] ^ 1])
    server.mode = ""
    failed = result(*copy, expected=2)
    assert failed["stage"] == "objects" and not failed["verified"]
    assert server.business_writes.count(copied_key) == 1
    assert not any(k.startswith("replica/points/") and "/probe-" not in k for k in server.data)
    server.data[copied_key] = dest_data

    wrong = root / "wrong.json"
    binding(wrong, "replica", "different")
    changed = copy[:]
    changed[changed.index("--destination") + 1] = wrong
    writes = server.business_writes[:]
    assert result(*changed, expected=1)["error"] == "REPLICA_BINDING_CHANGED"
    assert server.business_writes == writes

    server.mode = "commit-uncertain"
    interrupted = result(*copy, expected=2)
    assert interrupted["stage"] == "manifests" and interrupted["error"] == "WRITE_UNKNOWN"
    assert result(*fetch, expected=1)["error"] == "INCOMPLETE_REPLICA"
    server.mode = "before-complete"
    final = result(*copy, expected=2)
    assert final["stage"] == "seal" and final["error"] == "WRITE_UNKNOWN"
    assert result(*fetch, expected=1)["error"] == "INCOMPLETE_REPLICA"
    assert sum(k.startswith("replica/points/") and "/probe-" not in k for k in server.data) == 2
    server.mode = "seal-uncertain"
    sealed = result(*copy, expected=2)
    assert sealed["stage"] == "seal" and sealed["error"] == "WRITE_UNKNOWN"
    assert server.data["replica/replica.complete.json"] == plan.read_bytes()
    server.mode = ""
    assert result(*copy)["verified"]
    assert all(server.business_writes.count(k) == 1 for k in server.business_writes[server.business_writes.index(copied_key):])
    severed_source = [k for k in server.data if k.startswith("a/")]
    for k in severed_source:
        del server.data[k]
    assert result(*verify)["verified"]
    flags = [f"replica/replica.{status}.json" for status in ("intent", "complete")]
    saved_flags = [server.data.pop(k) for k in flags]
    assert result(*fetch, expected=1)["error"] == "REPLICA_PLAN_CHANGED"
    server.data.update(zip(flags, saved_flags))
    assert result(*fetch)["verified"]
    export = root / "export"
    export.mkdir()
    result(BIN/"pfs-restore", "--vault", recv, "--key", key, "export", point, export)
    assert (export / "files/one").read_bytes() == b"synthetic" * 10000
    print("PASS replica kill, lock, durable write intent, corruption, partial seal, detached verification, recovery")



if __name__ == "__main__":
    with Endpoint() as srv, tempfile.TemporaryDirectory() as tmp:
        thread = threading.Thread(target=srv.serve_forever)
        thread.start()
        try:
            tests(srv, Path(tmp).resolve())
        finally:
            srv.shutdown()
            thread.join()
