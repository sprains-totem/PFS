"""S3 multipart contract tests. Use loopback, synthetic data and isolated stores."""
import argparse
from collections import Counter
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import urllib.parse
import uuid
from xml.etree import ElementTree
from xml.sax.saxutils import escape

from runpy import run_path

legacy = run_path(str(Path(__file__).with_name("storage-faults.py")))
BaseHandler, BIN, result = (legacy[k] for k in ("Handler", "BIN", "result"))
MIB = 1024 * 1024


def tag(data):
    return '"' + hashlib.sha256(data).hexdigest()[:32] + '"'


class Endpoint(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.data = {}
        self.mode = ""
        self.business_writes = []
        self.parts = {}
        self.log = []
        self.held = threading.Event()
        self.release = threading.Event()


class Handler(BaseHandler):
    @property
    def args(self):
        return urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query, keep_blank_values=True)

    @property
    def business(self):
        return "/objects/" in self.key

    def session(self):
        upload = self.args["uploadId"][0]
        return self.server.parts.get((self.key, upload))

    def do_HEAD(self):
        if self.server.mode == "revoked":
            self.send(403)
        elif self.key in self.server.data:
            data = self.server.data[self.key]
            self.send(200, length=len(data), ETag=tag(data))
        else:
            self.send(404)

    def receive(self):
        return self.rfile.read(int(self.headers.get("Content-Length", "0")))

    def do_PUT(self):
        args = self.args
        if "uploadId" not in args:
            return super().do_PUT()
        session = self.session()
        if session is None:
            self.send(404)
            return
        n = int(args["partNumber"][0])
        data = self.receive()
        session[n] = data
        if self.business:
            self.server.log.append(("part", self.key, n))
            if self.server.mode == "hold" and n == 2:
                self.server.held.set()
                self.server.release.wait(20)
                self.close_connection = True
                return
        self.send(200, ETag=tag(data))

    def do_GET(self):
        args = self.args
        if "uploadId" not in args:
            if "list-type" in args or self.key not in self.server.data:
                return super().do_GET()
            data = self.server.data[self.key]
            rng = self.headers.get("Range")
            if rng:
                off, end = map(int, rng.removeprefix("bytes=").split("-"))
                self.send(206, data[off:end+1], ETag=tag(data),
                          Content_Range=f"bytes {off}-{end}/{len(data)}")
            else:
                self.send(200, data, ETag=tag(data))
            return
        session = self.session()
        if session is None:
            self.send(404)
            return
        if self.business:
            self.server.log.append(("list", self.key, 0))
        marker = int(args.get("part-number-marker", ["0"])[0])
        items = sorted((n, v) for n, v in session.items() if n > marker)
        page = items[:1]  # Force pagination without needing an 8 GiB upload.
        truncated = len(items) > len(page)
        upload = args["uploadId"][0]
        key = escape(self.key)
        out = f"<ListPartsResult><Key>{key}</Key><UploadId>{upload}</UploadId>"
        out += f"<IsTruncated>{str(truncated).lower()}</IsTruncated>"
        if truncated:
            n = marker if self.server.mode == "bad-marker" and self.business else page[-1][0]
            out += f"<NextPartNumberMarker>{n}</NextPartNumberMarker>"
        for n, v in page:
            out += f"<Part><PartNumber>{n}</PartNumber><Size>{len(v)}</Size><ETag>{tag(v)}</ETag></Part>"
        self.send(200, (out + "</ListPartsResult>").encode())

    def do_POST(self):
        args = self.args
        key = escape(self.key)
        if "uploads" in args:
            upload = uuid.uuid4().hex
            self.server.parts[self.key, upload] = {}
            if self.business:
                self.server.log.append(("start", self.key, 0))
            self.send(200, (f"<InitiateMultipartUploadResult><Key>{key}</Key>"
                            f"<UploadId>{upload}</UploadId></InitiateMultipartUploadResult>").encode())
            return
        session = self.session()
        if session is None:
            self.send(404)
            return
        raw = self.receive()
        assert self.headers.get("If-None-Match") == "*"
        if self.business:
            self.server.log.append(("complete", self.key, 0))
            if self.server.mode == "occupied":
                self.server.data[self.key] = b"occupied by another writer"
            if self.server.mode == "xml-error":
                self.send(200, b"<Error><Code>InternalError</Code></Error>")
                return
        if self.key in self.server.data and self.server.mode != "ignores-condition":
            self.send(412)
            return
        requested = [(int(p.findtext("PartNumber")), p.findtext("ETag"))
                     for p in ElementTree.fromstring(raw)]
        assert requested == [(n, tag(v)) for n, v in sorted(session.items())]
        data = b"".join(session[n] for n, _ in requested)
        self.server.data[self.key] = data
        del self.server.parts[self.key, args["uploadId"][0]]
        if self.business and self.server.mode == "complete-lost":
            self.close_connection = True
            return
        self.send(200, (f"<CompleteMultipartUploadResult><Key>{key}</Key>"
                        f"<ETag>{tag(data)}</ETag></CompleteMultipartUploadResult>").encode())

    def do_DELETE(self):
        upload = self.args["uploadId"][0]
        assert not self.business
        self.server.parts.pop((self.key, upload), None)
        self.send(204)


def prepare(root, large=20 * MIB):
    src, vault, recv, restored = (root / k for k in ("src", "vault", "recv", "restored"))
    for p in (src, vault, recv, restored):
        p.mkdir()
    key = root / "pfs.key"
    data = (bytes(range(251)) * (large // 251 + 1))[:large]
    (src / "sample.bin").write_bytes(data)
    (src / "empty").touch()
    cli = [BIN / "pfs", "--home", root / "catalog"]
    source = result(*cli, "add", src)["root"]
    result(*cli, "vault-init", vault, key)
    point = result(*cli, "capture", source, vault, key)["point"]
    return vault, key, point, data, recv, restored


def binding(root, endpoint, name, revision=0, prefix=None):
    p = root / f"{name}-{revision}.json"
    p.write_text(json.dumps({"root": endpoint, "plugin": "s3", "instance": name,
                             "region": "us-east-1", "prefix": prefix or name,
                             "binding_rev": revision}))
    return [BIN / "pfs-storage", "--binding", p]


def publish(cmd, vault, key, point):
    return [*cmd, "publish", vault, key, point, "--initialize", "--allow-test-writes"]


def fetch(cmd, key, point, data, recv, restored):
    assert result(*cmd, "fetch", recv, key, point)["verified"]
    result(BIN/"pfs-restore", "--vault", recv, "--key", key, "export", point, restored)
    assert (restored / "files/sample.bin").read_bytes() == data
    assert (restored / "files/empty").stat().st_size == 0


def faults(root, srv):
    endpoint = f"http://127.0.0.1:{srv.server_port}/bucket/"
    vault, key, point, data, recv, restored = prepare(root)
    (frozen,) = [p for p in (vault / "objects").iterdir() if p.stat().st_size >= 16 * MIB]
    name = f"objects/{frozen.name}"
    cmd = binding(root, endpoint, "resume")
    request = publish(cmd, vault, key, point)
    srv.mode = "hold"
    proc = subprocess.Popen(request, env={}, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert srv.held.wait(15), proc.poll()
        assert proc.poll() is None
        waits = list((vault / "staging/transfer").glob("*/multipart/*/part-00001.json"))
        assert len(waits) == 1
        proc.kill()
        proc.communicate(timeout=10)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.communicate(timeout=10)
        srv.release.set()
    assert proc.returncode < 0

    key_for = f"resume/{name}"
    manifest = f"points/{point}.bin"
    assert "resume/" + manifest not in srv.data
    old = srv.log[:]
    srv.mode = "revoked"
    assert result(*request, expected=1)["error"] == "PERMISSION_REQUIRED"
    assert old == srv.log
    moved = binding(root, endpoint, "resume", 2, "accidental-move")
    srv.mode = ""
    assert result(*publish(moved, vault, key, point), expected=2)["error"] == "TRANSFER_BINDING_CHANGED"
    assert old == srv.log

    # An incompatible checkpoint must cause zero business writes.
    ticket, = list((vault / "staging/transfer").glob("*/multipart/*/ticket.json"))
    original = ticket.read_bytes()
    state = json.loads(original)
    state["schema"] = 999
    ticket.write_text(json.dumps(state))
    assert result(*request, expected=2)["error"] == "MULTIPART_BINDING_CHANGED"
    assert old == srv.log
    ticket.write_bytes(original)

    # Bad pagination can never yield a plausible list of confirmed parts.
    srv.mode = "bad-marker"
    assert result(*request, expected=2)["error"] == "INVALID_MULTIPART_LIST"
    assert not any(action == "complete" for action, _, _ in srv.log)
    srv.mode = "complete-lost"
    rotated = binding(root, endpoint, "resume", 3)
    report = result(*publish(rotated, vault, key, point), expected=2)
    assert report["error"] == "WRITE_UNKNOWN" and report["stage"] == "objects"
    assert "resume/" + manifest not in srv.data and srv.data[key_for] == frozen.read_bytes()
    assert Counter(n for a, k, n in srv.log if a == "part" and k == key_for) == {1: 1, 2: 2, 3: 1}
    assert sum(a == "start" and k == key_for for a, k, _ in srv.log) == 1

    srv.mode = ""
    assert result(*publish(rotated, vault, key, point))["verified"]
    assert sum(a == "complete" and k == key_for for a, k, _ in srv.log) == 1
    fetch(rotated, key, point, data, recv, restored)

    for mode, expected in (("ignores-condition", "MULTIPART_DISABLED"),
                           ("occupied", "INVALID_LENGTH"),
                           ("xml-error", "WRITE_UNKNOWN")):
        srv.mode = mode
        cmd = binding(root, endpoint, mode)
        report = result(*publish(cmd, vault, key, point), expected=2)
        assert report["error"] == expected, report
        assert f"{mode}/{manifest}" not in srv.data
        if mode == "occupied":
            assert srv.data[f"{mode}/{name}"] == b"occupied by another writer"
        else:
            assert f"{mode}/{name}" not in srv.data
        if mode == "ignores-condition":
            assert not any(k.startswith(mode+"/") for _, k, _ in srv.log)

    print("PASS multipart restart, rotation, relisting, malformed pagination, conditional completion, embedded error, lost completion and independent recovery")


def minio(root, executable):
    lab = run_path(str(Path(__file__).with_name("storage-lab.py")))
    vault, key, point, data, recv, restored = prepare(root)
    service_root = root / "service"
    service_root.mkdir()
    with lab["serve"]("s3", service_root, executable) as endpoint:
        cmd = binding(root, endpoint, "real")
        run = lab["run"]
        report = run(*cmd, "probe", "--allow-test-writes")
        assert report["can_publish"] and report["multipart"]["supported"], report
        sent = run(*publish(cmd, vault, key, point))
        assert sent["verified"] and sent["capabilities"]["multipart"]["supported"]
        run(*cmd, "fetch", recv, key, point)
        result(BIN/"pfs-restore", "--vault", recv, "--key", key, "export", point, restored)
        assert (restored/"files/sample.bin").read_bytes() == data
        assert (restored/"files/empty").stat().st_size == 0
        # Replication uses its own target-scoped durable multipart state.
        dst = binding(root, endpoint, "replica")
        points = root/"points.json"
        points.write_text(json.dumps([point]))
        plan, state = root/"plan.json", root/"copy-state"
        run(*cmd, "replica-plan", "--destination", dst[-1], "--key", key, "--points-file", points, "--plan", plan,
            dest_auth=lab["AUTH"])
        copied = run(*cmd, "replica-copy", "--destination", dst[-1], "--key", key, "--plan", plan,
                     "--state", state, "--allow-test-writes", dest_auth=lab["AUTH"])
        assert copied["verified"] and copied["capabilities"]["multipart"]["supported"], copied
        assert run(*dst, "replica-verify", "--key", key, "--plan", plan)["verified"]
    print("PASS MinIO native multipart publish, pinned replica and offline plaintext recovery")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        if args.minio:
            minio(root, args.minio.resolve())
        else:
            with Endpoint() as srv:
                thread = threading.Thread(target=srv.serve_forever)
                thread.start()
                try:
                    faults(root, srv)
                finally:
                    srv.shutdown()
                    thread.join()
