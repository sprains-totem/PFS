"""Exercise managed imports through the actual CLI, including detached recovery."""
import argparse
import contextlib
import hashlib
import json
import runpy
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

BIN = Path(__file__).resolve().parents[1] / "target/release"


def run(name, *args, request=None, ok=True, auth=None):
    proc = subprocess.run(
        [BIN / name, *map(str, args)],
        input=None if request is None else json.dumps(request, ensure_ascii=False),
        text=True, encoding="utf-8", capture_output=True, timeout=90,
        env={"PFS_STORAGE_AUTH": auth} if auth else None,
    )
    assert (proc.returncode == 0) == ok, (name, args, proc.returncode, proc.stdout, proc.stderr)
    stream = proc.stdout if proc.returncode == 0 else proc.stderr
    return json.loads(stream) if stream.strip().startswith(("{", "[")) else stream.strip()


def storage_roundtrip(root, vault, key, spec, first, plugin, lab, minio):
    host = root / plugin
    for folder in ("objects", "points", "probe"):
        (host / "bucket" / "test" / folder).mkdir(parents=True)
    auth = lab["AUTH"] if lab else None
    backend = (lab["serve"](plugin, host, minio if plugin == "s3" else None)
               if lab else contextlib.nullcontext(str(host / "bucket")))
    copy = host / "copy"
    copy.mkdir()
    with backend as endpoint:
        binding = host / "binding.json"
        binding.write_text(json.dumps(dict(instance="import-" + plugin, plugin=plugin, prefix="test",
                                           root=endpoint, region="us-east-1")))
        command = ["pfs-storage", "--binding", binding]
        send = [*command, "publish", vault, key, first["point"], "--allow-test-writes", "--initialize"]
        report = run(*send, auth=auth)
        assert report["verified"] and report["created"] == 3 and "terminal" not in report, report
        assert run(*send, auth=auth)["created"] == 0
        assert run(*command, "fetch", copy, key, first["point"], auth=auth)["verified"]
    # No local staging files or storage connection are available here.
    retry = ["pfs", "--home", host / "independent", "import", copy, key]
    assert run(*retry, request=spec) == first
    assert run(*retry, "--source", root / "gone", request=spec) == first
    assert run("pfs-restore", "--vault", copy, "--key", key, "verify", first["point"])["verified"]
    print("PASS", plugin, "immutable publish, readback, replay and offline receipt reconstruction", flush=True)


def interrupted(root, home, vault, key):
    # Keep the readback long enough to terminate the process at a real
    # persistence boundary without instrumenting the production executable.
    source = root / "crash-test"
    block = bytes(range(256)) * 4096
    sha = hashlib.sha256()
    with source.open("wb") as stream:
        for _ in range(32):
            stream.write(block)
            sha.update(block)
    args = [BIN / "pfs", "--home", home, "import", vault, key, "--source", source]
    spec = dict(op_id=str(uuid.uuid4()), source_id=str(uuid.uuid4()), name="crash.bin",
                sha256=sha.hexdigest(), size=source.stat().st_size)
    old = set((vault / "points").glob("*.bin"))
    for phase in ("intent", "prepared", "published"):
        with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as proc:
            proc.stdin.write(json.dumps(spec).encode())
            proc.stdin.close()
            deadline = time.monotonic() + 60
            try:
                marker = vault / "staging/import" / (spec["op_id"] + (".bin" if phase == "intent" else ".ready"))
                while True:
                    assert proc.poll() is None, (phase, proc.stdout.read(), proc.stderr.read())
                    assert time.monotonic() < deadline, phase
                    if phase == "published":
                        if set((vault / "points").glob("*.bin")) - old:
                            break
                    elif marker.exists():
                        break
                    time.sleep(.002)
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=10)
        if phase == "prepared":
            source.unlink()
        receipt = run("pfs", "--home", home, "import", vault, key, request=spec)
        assert receipt["status"] == ("committed_local" if phase == "published" else "accepted_local")
        if phase == "intent":
            stable = receipt["point"], receipt["asset"], receipt["revision"]
        assert stable == (receipt["point"], receipt["asset"], receipt["revision"])
    assert run("pfs", *args[1:], request=spec) == receipt
    assert len(set((vault / "points").glob("*.bin")) - old) == 1
    print("PASS forced exit after intent, frozen manifest and publication with original IDs", flush=True)


def main():
    global BIN
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bins", type=Path, default=BIN)
    parser.add_argument("--minio", type=Path, help="also run MinIO and WsgiDAV via storage-lab.py")
    parser.add_argument("--interrupt", action="store_true")
    args = parser.parse_args()
    BIN = args.bins.resolve()
    with tempfile.TemporaryDirectory(prefix="pfs-import-") as temporary:
        root = Path(temporary).resolve()
        home, vault, key = root / "catalog", root / "vault", root / "key"
        source, restored = root / "source", root / "restore"
        content = bytes(range(251)) * 1024 + b"private"
        source.write_bytes(content)
        vault.mkdir()
        run("pfs", "--home", home, "vault-init", vault, key)
        spec = {
            "op_id": str(uuid.uuid4()), "source_id": str(uuid.uuid4()),
            "name": "照片/不是路径",
            "sha256": hashlib.sha256(content).hexdigest(), "size": len(content),
        }
        rejected = run("pfs", "--home", home, "import", vault, key, "--source", source,
                       request=spec, ok=False)
        assert rejected["code"] == "INVALID_IMPORT_NAME"
        spec["name"] = "采集.bin"
        first = run("pfs", "--home", home, "import", vault, key, "--source", source, request=spec)
        assert first["status"] == "committed_local"
        assert first["sha256"] == spec["sha256"] and first["size"] == len(content)
        source.unlink()
        status = run("pfs", "--home", home, "import", vault, key, request=spec)
        assert status == first
        run("pfs-restore", "--vault", vault, "--key", key,
            "verify", first["point"])
        restored.mkdir()
        run("pfs-restore", "--vault", vault, "--key", key,
            "export", first["point"], restored)
        assert (restored / f"files/import/{first['asset']}/{spec['name']}").read_bytes() == content
        changed = {**spec, "source_id": str(uuid.uuid4())}
        conflict = run("pfs", "--home", home, "import", vault, key, request=changed, ok=False)
        assert conflict["code"] == "IMPORT_ID_REUSED"
        print("PASS CLI managed import, source-offline retry, fingerprint conflict, detached restore")
        storage_roundtrip(root, vault, key, spec, first, "local", None, None)
        if args.interrupt:
            interrupted(root, home, vault, key)
        if args.minio:
            lab = runpy.run_path(str(Path(__file__).with_name("storage-lab.py")))
            for plugin in ("s3", "webdav"):
                storage_roundtrip(root, vault, key, spec, first, plugin, lab, args.minio.resolve())


if __name__ == "__main__":
    main()
