"""Measure and exercise authenticated range reads on synthetic data only."""
import argparse
import contextlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
import urllib.parse

from importlib.util import module_from_spec, spec_from_file_location

HERE = Path(__file__).resolve().parent
LAB = module_from_spec(spec := spec_from_file_location("storage_lab", HERE / "storage-lab.py"))
spec.loader.exec_module(LAB)
AUTH = {"PFS_STORAGE_AUTH": LAB.AUTH}
BIN = LAB.BIN
BLOCK = 65536
LENGTH = 8 * BLOCK + 73


@contextlib.contextmanager
def serve(upstream=None):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_HEAD(self):
            self.serve_read()

        def do_GET(self):
            self.serve_read()

        def serve_read(self):
            uri = urllib.parse.urlsplit(self.path)
            key = uri.path.removeprefix("/bucket/test/")
            ranged = self.headers.get("Range")
            object_read = key.startswith("objects/")
            self.server.requests.append((self.command, key, ranged, self.headers.get("If-Match")))
            if upstream:
                url = urllib.parse.urlsplit(upstream)
                # Retain the Host seen by the client for SigV4 validation.
                req = http.client.HTTPConnection(url.hostname, url.port, timeout=10)
                try:
                    req.request(self.command, self.path, headers=dict(self.headers))
                    reply = req.getresponse()
                    return self.respond(key, reply.status, reply.read(), reply.getheaders())
                finally:
                    req.close()
            data = self.server.data.get(key)
            if data is None:
                return self.respond(key, 404, b"")
            mode = self.server.mode if object_read else ""
            etag = 'W/"fixed"' if mode == "weak" else '"fixed"'
            if self.command == "HEAD":
                total = len(data) + (1 if mode == "length" else 0)
                return self.respond(key, 200, b"", [("Content-Length", str(total)), ("ETag", etag)])
            if mode == "revoked":
                return self.respond(key, 403, b"")
            if mode == "changed" and ranged and not ranged.startswith("bytes=0-"):
                return self.respond(key, 412, b"")
            if mode == "new-tag" and ranged and not ranged.startswith("bytes=0-"):
                etag = '"another"'
            if mode in ("full", "weak", "full-corrupt") or not ranged:
                if mode == "full-corrupt":
                    data = data[:-1] + bytes([data[-1] ^ 1])
                return self.respond(key, 200, data, [("ETag", etag)])
            a, b = map(int, re.fullmatch(r"bytes=(\d+)-(\d+)", ranged).groups())
            sliced = data[a:b+1]
            extra = []
            if mode == "bad-header" and a == 0:
                sliced = bytes([sliced[0] ^ 1]) + sliced[1:]
            if mode == "bad-block" and len(sliced) > 32:
                sliced = sliced[:-1] + bytes([sliced[-1] ^ 1])
            if mode == "shift":
                a += 1
            if mode == "duplicate":
                extra.append(("Content-Range", "invalid"))
            if mode == "encoding":
                extra.append(("Content-Encoding", "gzip"))
            if mode == "short":
                sliced = sliced[:-1]
            if mode == "overlong":
                sliced += b"x"
            self.respond(key, 206, sliced, [("ETag", etag),
                         ("Content-Range", f"bytes {a}-{b}/{len(data)}"), *extra])

        def respond(self, key, status, body, headers=()):
            self.send_response(status)
            hidden_headers = {"transfer-encoding", "connection", "server", "date"}
            for k, v in headers:
                if k.lower() not in hidden_headers:
                    self.send_header(k, v)
            if not any(k.lower() == "content-length" for k, _ in headers):
                self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command == "GET":
                if key.startswith("objects/"):
                    self.server.transferred.append((status, len(body)))
                try:
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.requests, server.transferred, server.data, server.mode = [], [], {}, ""
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server, f"http://127.0.0.1:{server.server_port}/bucket/"
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


def cmd(*args, env=None, result=None):
    p = subprocess.run(args, env=env or {}, capture_output=True, timeout=80)
    if result is None:
        assert p.returncode == 0, (args, p.returncode, p.stderr, p.stdout[:2000])
        return p.stdout
    assert p.returncode != 0 and not p.stdout, (args, p.returncode, p.stdout[:200], p.stderr)
    assert json.loads(p.stderr)["code"] == result, (result, p.stderr)


def report(*args, env=None):
    return json.loads(cmd(*args, env=env))


def store(root, endpoint, plugin, name="main"):
    path = root / (name + ".json")
    path.write_text(json.dumps({"instance": name, "root": str(endpoint),
                                "prefix": "test", "region": "us-east-1", "plugin": plugin}))
    return path, [BIN / "pfs-storage", "--binding", path]


def rehearsal(root, minio):
    source, vault, key = [root / n for n in ("source", "vault", "key")]
    source.mkdir()
    vault.mkdir()
    data = bytes(range(251)) * ((LENGTH + 250) // 251)
    data = data[:LENGTH]
    (source / "asset.bin").write_bytes(data)
    (source / "empty").touch()
    pfs = [BIN / "pfs", "--home", root / "catalog"]
    source_id = report(*pfs, "add", source)["root"]
    report(*pfs, "vault-init", vault, key)
    point = report(*pfs, "capture", source_id, vault, key)["point"]
    meta = report(BIN / "pfs-restore", "--vault", vault, "--key", key, "inspect", point)
    entries = {Path(e["paths"][0]).name: e for e in meta["entries"]}
    asset = entries["asset.bin"]["asset"]
    obj = meta["objects"][entries["asset.bin"]["blob_id"]]
    cipher_size = obj["cipher_size"]

    def read(read_cmd, off=0, size=1, *opts, asset_id=asset, env=AUTH, result=None):
        return cmd(*read_cmd, "read", key, point, asset_id, str(off), str(size), *map(str, opts),
                   env=env, result=result)

    for plugin in ("s3", "webdav"):
        area = root / (plugin + "-server")
        for name in ("probe", "objects", "points"):
            (area / "bucket/test" / name).mkdir(parents=True)
        with LAB.serve(plugin, area, minio if plugin == "s3" else None) as upstream:
            _, origin = store(area, upstream, plugin, plugin + "-origin")
            pub = report(*origin, "publish", vault, key, point, "--initialize", "--allow-test-writes", env=AUTH)
            assert pub["verified"], pub
            with serve(upstream) as (proxy, endpoint):
                _, read_cmd = store(area, endpoint, plugin, "read")
                measures = []
                for off, size, expected_wire in (
                    (0, 1, 32 + BLOCK + 16),
                    (BLOCK - 7, 22, 32 + 2 * (BLOCK + 16)),
                    (2 * BLOCK - 7, 22, 32 + 2 * (BLOCK + 16)),
                    (LENGTH - 9, 500, 32 + 73 + 16),
                    (2**64 - 1, 32, 32),
                    (BLOCK, 0, 32),
                ):
                    proxy.requests.clear()
                    proxy.transferred.clear()
                    assert read(read_cmd, off, size) == data[off:off+size]
                    assert [code for code, _ in proxy.transferred] == [206] * len(proxy.transferred)
                    actual_wire = sum(n for _, n in proxy.transferred)
                    assert actual_wire == expected_wire, (plugin, off, proxy.transferred)
                    gets = [q for q in proxy.requests if q[0] == "GET" and q[1].startswith("objects/")]
                    assert len({q[3] for q in gets}) == 1 and gets[0][3]
                    measures.append({"offset": off, "length": size, "ciphertext_bytes": actual_wire,
                                     "range_requests": len(gets)})
                assert read(read_cmd, asset_id=entries["empty"]["asset"]) == b""
                read(read_cmd, env={}, result="PERMISSION_REQUIRED")
                print(json.dumps({"backend": plugin, "whole_ciphertext_bytes": cipher_size,
                                  "verified_ranges": measures}), flush=True)

                known = area / "known.json"
                known.write_text(json.dumps([point]))
                role = area / "role"
                pin = area / "recovery.pin"
                # The measurement proxy is read-only. Pin the actual endpoint.
                report(*origin, "role-adopt", "--role-home", role, "--key", key,
                       "--points-file", known, "--allow-test-writes", env=AUTH)
                report(*origin, "role-pin", "--role-home", role, point, pin, env=AUTH)
                read(origin, result="RECOVERY_PIN_REQUIRED")
                assert read(origin, LENGTH - 10, 10, "--recovery-pin", pin) == data[-10:]
                read(read_cmd, 0, 1, "--recovery-pin", pin, result="ROLE_BINDING_CHANGED")

    local = root / "local"
    local.mkdir()
    shutil.copytree(vault, local / "test")
    _, read_cmd = store(root, local, "local", "local")
    assert read(read_cmd, BLOCK - 7, 22) == data[BLOCK-7:BLOCK+15]

    dst = root / "replica"
    (dst / "test").mkdir(parents=True)
    dst_binding, dst_cmd = store(root, dst, "local", "replica")
    plan = root / "replica.json.pinned"
    known = root / "known.json"
    known.write_text(json.dumps([point]))
    report(*read_cmd, "replica-plan", "--destination", dst_binding, "--key", key, "--points-file", known,
           "--plan", plan)
    report(*read_cmd, "replica-copy", "--destination", dst_binding, "--key", key, "--plan", plan,
           "--state", root / "copy-state", "--allow-test-writes")
    assert read(dst_cmd, BLOCK + 3, 25, "--replica-plan", plan) == data[BLOCK+3:BLOCK+28]
    (dst / "test/replica.intent.json").unlink()
    read(dst_cmd, 0, 1, "--replica-plan", plan, result="INCOMPLETE_REPLICA")
    (dst / "test/replica.complete.json").unlink()
    read(dst_cmd, 0, 1, "--replica-plan", plan, result="REPLICA_PLAN_CHANGED")

    with serve() as (srv, endpoint):
        _, read_cmd = store(root, endpoint, "webdav", "faults")
        srv.data = {str(f.relative_to(vault)): f.read_bytes()
                    for pattern in ("vault.meta.json", "objects/*.bin", "points/*.bin") for f in vault.glob(pattern)}
        for fault, error in (
            ("revoked", "PERMISSION_REQUIRED"), ("bad-header", "INVALID_HEADER"),
            ("bad-block", "INTEGRITY_FAILED"), ("changed", "PRECONDITION_FAILED"),
            ("new-tag", "VERSION_CHANGED"), ("length", "INVALID_LENGTH"),
            ("shift", "INVALID_RANGE_RESPONSE"), ("short", "INVALID_RANGE_RESPONSE"),
            ("overlong", "INVALID_RANGE_RESPONSE"), ("encoding", "INVALID_RESPONSE"),
            ("duplicate", "INVALID_RESPONSE"),
        ):
            srv.mode = fault
            srv.requests.clear()
            read(read_cmd, 2 * BLOCK - 7, 22, "--max-whole-bytes", cipher_size,
                 result=error)
            assert not any(m == "GET" and k.startswith("objects/") and not r for m, k, r, _ in srv.requests)
        for fault, error in (("weak", "RANGE_VERSION_UNAVAILABLE"), ("full", "RANGE_UNSUPPORTED")):
            srv.mode = fault
            read(read_cmd, result=error)
            srv.requests.clear()
            read(read_cmd, 0, 1, "--max-whole-bytes", cipher_size - 1, result="WHOLE_OBJECT_LIMIT")
            assert not any(m == "GET" and k.startswith("objects/") and not r for m, k, r, _ in srv.requests)
            assert read(read_cmd, 0, 1, "--max-whole-bytes", cipher_size) == data[:1]
        srv.mode = "full-corrupt"
        read(read_cmd, 0, 1, "--max-whole-bytes", cipher_size, result="INTEGRITY_FAILED")
        print("local, trusted replica, managed pin, and fault checks passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", required=True, type=lambda s: Path(s).resolve())
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="pfs-range-") as directory:
        rehearsal(Path(directory).resolve(), args.minio)
