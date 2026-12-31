"""Check Windows capabilities and native filesystem behavior on synthetic NTFS data."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import uuid


def run(*args, error=None, body=None):
    result = subprocess.run(args, input=body, capture_output=True, timeout=45)
    assert result.returncode == (1 if error else 0), (args, result.stderr, result.stdout)
    data = json.loads(result.stderr if error else result.stdout)
    if error:
        assert data["code"] == error, data
    return data


def main(bins):
    assert os.name == "nt"
    cli, restore, worker, storage = (bins / (name + ".exe") for name in
                                     ("pfs", "pfs-restore", "pfs-worker", "pfs-storage"))
    for binary in (cli, restore, worker, storage):
        info = run(binary, "describe")
        assert info["sdk_api"] == 1 and not info["authoritative_publish"]
        assert not {"publish_point", "archive", "archive_queue", "snapshot_replica_copy",
                    "sync_preview"}.intersection(info["features"])
    run(storage, "probe", "--allow-test-writes", error="UNSUPPORTED_STORAGE_WRITE")
    with tempfile.TemporaryDirectory(prefix="pfs-win-") as name:
        root = Path(name).resolve()
        catalog = root / "catalog"
        source = root / "原始资料"
        source.mkdir()
        note = source / "样本.txt"
        note.write_bytes(b"PFS native NTFS test")
        os.link(note, source / "alias.txt")
        c = (cli, "--home", catalog)
        report = run(*c, "add", source)
        assert report["scan"]["entries"] == 2 and report["scan"]["reads"] == 0, report
        assert run(worker, "--home", catalog)["scan"]["reads"] == 0
        assert run(*c, "query")["items"][0]["known"] == 2
        # A second directory entry on the same file needs no hashing. A real
        # copy creates a candidate pair. Neither is read on the next scan.
        copy = source / "copy.txt"
        copy.write_bytes(note.read_bytes())
        scan = run(*c, "scan")
        assert scan["reads"] == 2 and scan["entries"] == 3, scan
        assert run(worker, "--home", catalog)["scan"]["reads"] == 0
        records = run(*c, "duplicates")["groups"][0]["records"]
        assert sorted(len(record["paths"]) for record in records) == [1, 2]
        run(*c, "preview", json.dumps({"op":"archive","target":str(root / "links"),
                                        "by":"kind","filter":{}}), error="UNSUPPORTED_ARCHIVE_LINKS")
        # Create owned, private directories with the same native DACL primitive as the CLI.
        private = root / "private"
        run(cli, "--home", private, "sources")
        vault, key, output = private / "vault", private / "key.pfskey", private / "restore"
        vault.mkdir()
        output.mkdir()
        run(*c, "vault-init", vault, key)
        point = run(*c, "capture", report["root"], vault, key)["point"]
        imported = root / "私有导入.bin"
        imported.write_bytes(b"Windows managed import")
        request = {
            "op_id": str(uuid.uuid4()), "source_id": str(uuid.uuid4()),
            "name": "导入副本.bin", "sha256": hashlib.sha256(imported.read_bytes()).hexdigest(),
            "size": imported.stat().st_size,
        }
        receipt = run(*c, "import", vault, key, "--source", imported,
                      body=json.dumps(request, ensure_ascii=False).encode())
        assert receipt["status"] == "committed_local"
        imported.unlink()
        assert run(*c, "import", vault, key, body=json.dumps(request).encode()) == receipt
        recovery = (restore, "--vault", vault, "--key", key)
        assert run(*recovery, "verify", point)["verified"]
        assert run(*recovery, "verify", receipt["point"])["verified"]
        run(*recovery, "export", point, output, error="EXPAND_LINKS_REQUIRED")
        assert not list(output.iterdir())
        run(*recovery, "export", point, output, "--expand-links")
        assert (output / "files" / copy.name).read_bytes() == copy.read_bytes()
        assert not os.path.samefile(output / "files" / note.name, output / "files" / "alias.txt")
        assert (output / "files" / note.name).read_bytes() == note.read_bytes()
        assert (output / "files" / "alias.txt").read_bytes() == note.read_bytes()
        # An unexpected ACL grant must block re-opening the private directory.
        subprocess.run(["icacls", str(private), "/grant", "*S-1-1-0:(R)"], check=True)
        run(cli, "--home", private, "sources", error="INSECURE_WINDOWS_ACL")
    print("PASS NTFS identity, worker scan, archive and storage refusal, managed import, private recovery and ACL rejection")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bins", type=Path, default=Path("target/release"))
    main(parser.parse_args().bins.resolve())
