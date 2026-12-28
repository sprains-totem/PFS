"""Local-only storage contract and recovery rehearsal. See docs/storage.md."""
import contextlib
import json
import logging
import os
import subprocess
import tempfile
import threading
import argparse
import socket
import time
import uuid
from pathlib import Path
from werkzeug.serving import make_server
from cheroot.wsgi import Server
from wsgidav.wsgidav_app import WsgiDAVApp
from moto.server import DomainDispatcherApplication, create_backend_app
import boto3

BIN = Path(__file__).resolve().parents[1] / "target/release"
logging.getLogger("werkzeug").setLevel(logging.ERROR)
AUTH = "example:synthetic"
REGION = "us-east-1"


@contextlib.contextmanager
def serve(plugin, root, minio=None):
    if plugin == "s3" and minio is not None:
        with socket.socket() as reservation, socket.socket() as console:
            reservation.bind(("127.0.0.1", 0))
            console.bind(("127.0.0.1", 0))
            address = "127.0.0.1:" + str(reservation.getsockname()[1])
            console_address = "127.0.0.1:" + str(console.getsockname()[1])
        service = subprocess.Popen([minio, "server", "--quiet", "--address", address,
                                    "--console-address", console_address, root / "minio"],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   env={"HOME":str(root), "MINIO_ROOT_USER": "example",
                                        "MINIO_ROOT_PASSWORD":"synthetic"})
        try:
            url = "http://" + address
            for attempt in range(100):
                if service.poll() is not None:
                    raise RuntimeError("MinIO exited")
                try:
                    with socket.create_connection(("127.0.0.1", int(address.split(":")[-1])), timeout=.1):
                        break
                except OSError:
                    time.sleep(.1)
            create_bucket(url)
            yield url + "/bucket/"
        finally:
            service.terminate()
            service.wait(timeout=15)
        return
    if plugin == "s3":
        app = DomainDispatcherApplication(create_backend_app)
    elif plugin == "webdav":
        app = WsgiDAVApp({"provider_mapping": {"/": str(root)},
                          "http_authenticator": {"accept_basic": True, "accept_digest": False,
                                                 "default_to_digest": False},
                          "simple_dc": {"user_mapping": {"*": {"example": {"password": "synthetic"}}}},
                          "verbose": 0})
    else:
        yield str(root / "bucket")
        return
    if plugin == "webdav":
        srv = Server(("127.0.0.1", 0), app, timeout=10)
        srv.prepare()
        port = srv.bind_addr[1]
        serve_forever, close = srv.serve, srv.stop
    else:
        srv = make_server("127.0.0.1", 0, app, threaded=True)
        port = srv.server_port
        serve_forever = srv.serve_forever
        def close():
            srv.shutdown()
            srv.server_close()
    thread = threading.Thread(target=serve_forever, daemon=True)
    thread.start()
    try:
        url = f"http://127.0.0.1:{port}"
        if plugin == "s3":
            create_bucket(url)
        yield url + "/bucket/"
    finally:
        close()
        thread.join()


def create_bucket(url):
    client = boto3.client("s3", endpoint_url=url, region_name=REGION,
                          aws_access_key_id="example", aws_secret_access_key="synthetic")
    client.create_bucket(Bucket="bucket")


def run(*args, ok=True, dest_auth=None):
    env = {"PFS_STORAGE_AUTH": AUTH} if args[0].name == "pfs-storage" else {}
    if dest_auth is not None:
        env["PFS_STORAGE_DEST_AUTH"] = dest_auth
    proc = subprocess.run(args, capture_output=True,
                          env=env, timeout=60)
    assert (proc.returncode == 0) == ok, (proc.returncode, proc.stderr[:1000], proc.stdout[:1000])
    return json.loads(proc.stdout or proc.stderr)


def test(plugin, root, minio=None):
    for name in ("probe", "objects", "points"):
        (root / "bucket/test" / name).mkdir(parents=True)
    with serve(plugin, root, minio) as endpoint:
        binding = root / "target.json"
        binding.write_text(json.dumps({"instance": "test-" + plugin, "plugin": plugin, "root": endpoint,
                                       "prefix": "test", "region": REGION}))
        cmd = [BIN / "pfs-storage", "--binding", binding]
        report = run(*cmd, "probe", "--allow-test-writes")
        print(plugin, {k: report[k] for k in ["range","conditional","discovery","readback","can_publish","multipart"]}, flush=True)
        assert report["readback"] and report["discovery"] and not report["delete"]
        expected = set(report["residual"])
        listed = set(run(*cmd, "list", "probe/", "--limit", "1"))
        possible = set((report["multipart"] or {}).get("residual", []))
        assert expected <= listed <= expected | possible
        if minio is not None:
            assert report["multipart"]["supported"], report
            assert possible <= listed
        if plugin == "webdav" or minio is not None:
            denied = subprocess.run([*cmd, "list", "probe/"], env={}, capture_output=True)
            assert denied.returncode != 0
        if "publish" in subprocess.check_output([*cmd, "--help"]).decode():
            transport(cmd, root, report)


def transport(cmd, root, report, destination=None, disconnect_source=None):
    src, vault, key, copy, out = [root / name for name in ("src", "vault", "key", "copy", "out")]
    for folder in (src, vault, copy, out):
        folder.mkdir()
    data = bytes(range(251)) * 1000
    (src / "源文件.bin").write_bytes(data)
    (src / "empty").touch()
    os.link(src / "源文件.bin", src / "alias")
    pfs = [BIN / "pfs", "--home", root / "catalog"]
    source = run(*pfs, "add", src)["root"]
    run(*pfs, "vault-init", vault, key)
    (src / "改动历史.txt").write_bytes(b"first version")
    run(*pfs, "scan")
    for name, dynamic in (("图片名单", False), ("图片规则", True)):
        plan = run(*pfs, "preview", json.dumps({"op":"save", "name":name, "dynamic":dynamic,
                                                "filter":{"kind":"图片"}}))["plan"]
        run(*pfs, "commit", plan)
    point = run(*pfs, "capture", source, vault, key)["point"]
    send = [*cmd, "publish", vault, key, point, "--allow-test-writes", "--initialize"]
    if not report["can_publish"]:
        assert run(*send, ok=False)["error"].startswith("PUBLISH_DISABLED")
        return
    result = run(*send)
    assert result["verified"] and result["created"] == 5
    assert run(*send)["created"] == 0
    (src / "改动历史.txt").write_bytes(b"second version")
    run(*pfs, "scan")
    second = run(*pfs, "capture", source, vault, key)["point"]
    run(*cmd, "publish", vault, key, second, "--allow-test-writes")
    replica = root / "replica"
    for folder in ("probe", "objects", "points"):
        (replica / folder).mkdir(parents=True)
    body = json.loads(Path(cmd[2]).read_text())
    if destination is not None:
        dest, dest_auth = destination, AUTH
    elif body["plugin"] == "local":
        dest = {"instance":"independent-copy", "plugin":"local", "root":str(replica)}
        dest_auth = None
    else:
        for folder in ("probe", "objects", "points"):
            (root / "bucket/copy" / folder).mkdir(parents=True)
        dest = {**body, "instance":"independent-copy", "prefix":"copy"}
        dest_auth = AUTH
    dest_binding = root / "destination.json"
    dest_binding.write_text(json.dumps(dest))
    known = root / "known.json"
    known.write_text(json.dumps([point, second]))
    snapshot = root / "replica-plan.json"
    opts = ["--key", key, "--plan", snapshot]
    plan_cmd = [*cmd, "replica-plan", "--destination", dest_binding, "--points-file", known, *opts]
    assert run(*plan_cmd, dest_auth=dest_auth)["points"] == 2
    copy_cmd = [*cmd, "replica-copy", "--destination", dest_binding, "--state", root/"state",
                "--allow-test-writes", *opts]
    copied = run(*copy_cmd, dest_auth=dest_auth)
    assert copied["verified"] and copied["objects"] == 4 and copied["created"] == 4, copied
    assert run(*copy_cmd, dest_auth=dest_auth)["created"] == 0
    dst = [BIN/"pfs-storage", "--binding", dest_binding]
    run(*dst, "publish", vault, key, second, "--allow-test-writes", ok=False)
    if body["plugin"] == "local":
        local = root / "replica"
        restore = [BIN/"pfs-restore", "--vault", local, "--key", key]
        intent, complete = [local/f"replica.{status}.json" for status in ("intent", "complete")]
        outside_intent, outside_complete = root/"held.intent", root/"held.complete"
        complete.rename(outside_complete)
        assert run(*restore, "list", ok=False)["error"] == "INCOMPLETE_REPLICA"
        assert run(*dst, "fetch", copy, key, point, ok=False)["error"] == "INCOMPLETE_REPLICA"
        intent.rename(outside_intent)
        assert run(*restore, "--replica-plan", snapshot, "list", ok=False)["error"] == "REPLICA_PLAN_CHANGED"
        outside_intent.rename(intent)
        outside_complete.rename(complete)
        assert len(run(*restore, "--replica-plan", snapshot, "list")) == 2
        local_manifest = local/"points"/f"{point}.bin"
        expected = local_manifest.read_bytes()
        local_manifest.write_bytes(expected[:-1] + bytes([expected[-1] ^ 1]))
        assert run(*restore, "inspect", point, ok=False)["error"] == "REPLICA_MANIFEST_CHANGED"
        local_manifest.write_bytes(expected)
        local_header = local/"vault.meta.json"
        expected = local_header.read_bytes()
        local_header.write_bytes(expected + b" ")
        assert run(*restore, "list", ok=False)["error"] == "REPLICA_HEADER_CHANGED"
        local_header.write_bytes(expected)
        run(*pfs, "capture", source, local, key, ok=False)
    if disconnect_source is not None:
        disconnect_source()
    vault.rename(root / "detached-vault")
    src.rename(root / "detached-source")
    (root / "catalog").rename(root / "detached-catalog")
    received = run(*dst, "fetch", copy, key, point, "--replica-plan", snapshot)
    assert received["verified"] and received["objects"] == 3
    restored = run(BIN / "pfs-restore", "--vault", copy, "--key", key, "export", point, out)
    assert restored["links"] == 1 and (out / "files/源文件.bin").read_bytes() == data
    assert (out / "files/改动历史.txt").read_bytes() == b"first version"
    assert run(*dst, "replica-verify", *opts)["objects"] == 4
    out2 = root / "out2"
    out2.mkdir()
    run(*dst, "fetch", copy, key, second, "--replica-plan", snapshot)
    run(BIN/"pfs-restore", "--vault", copy, "--key", key, "export", second, out2)
    assert (out2 / "files/改动历史.txt").read_bytes() == b"second version"
    a, b = (json.loads((folder / "pfs-catalog.json").read_text()) for folder in (out, out2))
    assert b["parent"] == a["id"] and a["catalog"]["sets"] == b["catalog"]["sets"]
    assert a["catalog"]["sets"], a["catalog"]
    assert {tuple(e["paths"]): e["asset"] for e in a["entries"]} == {tuple(e["paths"]): e["asset"] for e in b["entries"]}
    print("PASS publish, replay, two-point replica, detached fetch, verified historical exports")


def cross_backend(root, source_plugin, destination_plugin, minio):
    source_root, destination_root = root / "service-a", root / "service-b"
    source_root.mkdir()
    destination_root.mkdir()
    # Moto's two WSGI listeners can share in-process bucket state.
    prefix = "cross-" + uuid.uuid4().hex
    for store_root in (source_root, destination_root):
        for folder in ("probe", "objects", "points"):
            (store_root / "bucket" / prefix / folder).mkdir(parents=True)
    with contextlib.ExitStack() as source_stack:
        with serve(destination_plugin, destination_root, minio) as destination:
            source = source_stack.enter_context(serve(source_plugin, source_root, minio))
            binding = root/"source.json"
            binding.write_text(json.dumps({"instance":"cross-source", "plugin":source_plugin,
                                           "root":source, "prefix":prefix, "region":REGION}))
            cmd = [BIN/"pfs-storage", "--binding", binding]
            report = run(*cmd, "probe", "--allow-test-writes")
            assert report["can_publish"], report
            target = {"instance":"cross-destination", "plugin":destination_plugin,
                      "root":destination, "prefix":prefix, "region":REGION}
            transport(cmd, root, report, target, source_stack.close)
            print(f"PASS {source_plugin} -> {destination_plugin}, source service stopped", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", type=Path)
    parser.add_argument("--cross-backend", action="store_true")
    args = parser.parse_args()
    for plugin in (("s3",) if args.minio else ("local", "s3", "webdav")):
        with tempfile.TemporaryDirectory() as tmp:
            test(plugin, Path(tmp).resolve(), args.minio.resolve() if args.minio else None)
    if args.cross_backend:
        for a, b in (("s3", "webdav"), ("webdav", "s3")):
            with tempfile.TemporaryDirectory() as tmp:
                cross_backend(Path(tmp).resolve(), a, b, args.minio.resolve() if args.minio else None)
