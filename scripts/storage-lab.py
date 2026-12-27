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


def run(*args, ok=True):
    proc = subprocess.run(args, capture_output=True,
                          env={"PFS_STORAGE_AUTH": AUTH} if args[0].name == "pfs-storage" else {})
    assert (proc.returncode == 0) == ok, (proc.returncode, proc.stderr[:400])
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
        print(plugin, {k: report[k] for k in ["range","conditional","discovery","readback","can_publish"]}, flush=True)
        assert report["readback"] and report["discovery"] and not report["delete"]
        assert sorted(run(*cmd, "list", "probe/", "--limit", "1")) == sorted(report["residual"])
        if plugin == "webdav" or minio is not None:
            denied = subprocess.run([*cmd, "list", "probe/"], env={}, capture_output=True)
            assert denied.returncode != 0
        if "publish" in subprocess.check_output([*cmd, "--help"]).decode():
            transport(cmd, root, report)


def transport(cmd, root, report):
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
    point = run(*pfs, "capture", source, vault, key)["point"]
    send = [*cmd, "publish", vault, key, point, "--allow-test-writes", "--initialize"]
    if not report["can_publish"]:
        assert run(*send, ok=False)["error"].startswith("PUBLISH_DISABLED")
        return
    result = run(*send)
    assert result["verified"] and result["created"] == 4
    assert run(*send)["created"] == 0
    vault.rename(root / "detached-vault")
    src.rename(root / "detached-source")
    (root / "catalog").rename(root / "detached-catalog")
    received = run(*cmd, "fetch", copy, key, point)
    assert received["verified"] and received["objects"] == 2
    restored = run(BIN / "pfs-restore", "--vault", copy, "--key", key, "export", point, out)
    assert restored["links"] == 1 and (out / "files/源文件.bin").read_bytes() == data
    print("PASS publish, replay, detached fetch, verified export")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minio", type=Path)
    args = parser.parse_args()
    for plugin in (("s3",) if args.minio else ("local", "s3", "webdav")):
        with tempfile.TemporaryDirectory() as tmp:
            test(plugin, Path(tmp).resolve(), args.minio.resolve() if args.minio else None)
