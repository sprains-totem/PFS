#!/usr/bin/env python3
"""Assemble platform packages and verify the exact Release asset inventory."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import stat
import subprocess
import tarfile
import tempfile
from zipfile import ZIP_DEFLATED, ZipFile

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / "dist"
VERSION = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+(?:[-.][0-9A-Za-z.-]+)?\Z")
PLATFORMS = ("macOS-arm64", "macOS-x64", "Windows-x64", "Linux-x64", "Linux-arm64")
ANDROID_APKS = ("PFS-Android-debug.apk", "PFS-Android-unsigned.apk")
HOSTS = ("pfs", "pfs-worker", "pfs-restore", "pfs-storage")
DOCUMENTS = ("README.md", "LICENSE", *("docs/" + name for name in (
    "acceptance.md", "android.md", "format.md", "hosts.md", "import.md", "performance.jsonl",
    "portable-desktop.md", "recovery-migration.md", "storage.md", "sync-preview.md", "worker.md",
)))


def package_name(version, platform):
    return f"PFS-{version}-{platform}" + (".tar.gz" if platform.startswith("Linux") else ".zip")


def assets(version):
    return sorted([*(package_name(version, platform) for platform in PLATFORMS), *ANDROID_APKS])


def identity(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        while block := stream.read(1024 * 1024):
            h.update(block)
    return {"name": path.name, "bytes": path.stat().st_size, "sha256": h.hexdigest()}


def digest_list(records):
    return "".join(f'{item["sha256"]}  {item["name"]}\n' for item in records)


def regular_tree(root):
    for entry in sorted(root.rglob("*")):
        mode = entry.lstat().st_mode
        if stat.S_ISREG(mode):
            yield entry
        elif not stat.S_ISDIR(mode):
            raise ValueError(f"Unexpected entry in bundle: {entry.name}")


def check_executable(path, platform):
    if not path.is_file() or path.is_symlink():
        raise ValueError(f"Missing executable: {path.name}")
    with path.open("rb") as stream:
        head = stream.read(64)
        arm = platform.endswith("arm64")
        if platform.startswith("Linux"):
            ok = (head[:6] == bytes.fromhex("7f454c460201")
                  and head[18:20] == struct.pack("<H", 183 if arm else 62))
        elif platform.startswith("macOS"):
            ok = (head[:4] == bytes.fromhex("cffaedfe")
                  and head[4:8] == struct.pack("<I", 0x100000C if arm else 0x1000007))
        else:
            ok = len(head) == 64 and head.startswith(b"MZ")
            if ok:
                stream.seek(int.from_bytes(head[60:64], "little"))
                ok = stream.read(6) == bytes.fromhex("504500006486")
        if not ok or (not platform.startswith("Windows") and not os.access(path, os.X_OK)):
            raise ValueError(f"Wrong architecture or permissions for {platform}: {path.name}")


def validate_bundle(root):
    if root.is_symlink() or not root.is_dir():
        raise ValueError("Expected an application directory")
    for item in root.rglob("*"):
        if item.is_symlink():
            # PyInstaller links shared libraries within its own runtime.
            if not item.resolve(strict=True).is_relative_to(root.resolve()) or not item.is_file():
                raise ValueError("External or directory link in application")
        elif not (item.is_file() or item.is_dir()):
            raise ValueError("Special file in application")
        if item.name.lower() in {"pat.txt", ".git", ".local-dev", ".ds_store"} or (
            item.name.lower().endswith((".pfskey", ".key", ".sqlite", ".jks", ".keystore"))
            or item.name.lower().startswith(".env")
        ):
            raise ValueError("Unexpected private data in bundle")


def assemble(platform, version, download_dir, binaries, desktop):
    suffix = ".exe" if platform.startswith("Windows") else ""
    for host in HOSTS:
        check_executable(binaries / (host + suffix), platform)
    if platform.startswith("macOS"):
        validate_bundle(BUILD / "PFS.app")
        for name in ("PFS", "pfs-engine", "pfs-restore"):
            check_executable(BUILD / "PFS.app/Contents/MacOS" / name, platform)
    else:
        validate_bundle(desktop)
        check_executable(desktop / ("PFSDesktop" + suffix), platform)
    archive = download_dir / package_name(version, platform)
    download_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=download_dir) as tmp:
        base = Path(tmp).resolve()
        dest = base / f"PFS-{version}-{platform}"
        dest.mkdir()
        for doc in DOCUMENTS:
            out = dest / doc
            out.parent.mkdir(exist_ok=True)
            if doc.endswith(".md"):
                body = (ROOT / doc).read_text(encoding="utf-8")
                url = f"https://github.com/sprains-totem/PFS/blob/{version}/"
                body = re.sub(r"\]\(\.\./(?=(?:scripts|core|apps|storage)/)", "](" + url, body)
                out.write_text(body, encoding="utf-8")
            else:
                shutil.copyfile(ROOT / doc, out)
        if platform.startswith("macOS"):
            subprocess.run(["codesign", "--verify", "--strict", "--deep", str(BUILD / "PFS.app")], check=True)
            shutil.copytree(BUILD / "PFS.app", dest / "PFS.app", symlinks=True)
            for entry in regular_tree(dest):
                if entry.stat().st_size == 0:
                    raise ValueError(f"Empty bundle entry: {entry.name}")
        else:
            shutil.copytree(desktop, dest / "PFS Desktop", symlinks=False)
        tools = dest / "cli"
        tools.mkdir()
        for host in HOSTS:
            file = f"{host}{suffix}"
            shutil.copy2(binaries / file, tools / file)
            if host == "pfs" and not platform.startswith("macOS"):
                shutil.copy2(binaries / file, dest / "PFS Desktop" / file)
        temporary = base / archive.name
        if platform.startswith("macOS"):
            subprocess.run(["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", str(dest), str(temporary)], check=True)
        elif platform.startswith("Linux"):
            with tarfile.open(temporary, mode="w:gz") as tar:
                tar.add(dest, arcname=dest.name)
        else:
            with ZipFile(temporary, "w", ZIP_DEFLATED, compresslevel=6) as zipped:
                for file in regular_tree(dest):
                    zipped.write(file, file.relative_to(base).as_posix())
        os.replace(temporary, archive)
    print(archive)


def inventory(directory, version, commit, write=False):
    if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", commit):
        raise ValueError("Expected a full Git commit")
    expected = set(assets(version))
    metadata = {"SHA256SUMS", "release-manifest.json"}
    actual = {p.name for p in directory.iterdir()}
    if actual - metadata != expected or (not write and not metadata <= actual):
        raise ValueError(f"Release assets differ: missing {expected-actual}, unexpected {actual-expected-metadata}")
    paths = [directory / name for name in sorted(expected)]
    if any(p.is_symlink() or not p.is_file() or not p.stat().st_size for p in paths):
        raise ValueError("Release assets must be nonempty regular files")
    if not write and any((directory / name).is_symlink() or not (directory / name).is_file()
                         for name in metadata):
        raise ValueError("Invalid metadata file")
    records = [identity(p) for p in paths]
    manifest = {"version": version, "commit": commit, "assets": records}
    sums = digest_list(records)
    if write:
        for name, value in (("release-manifest.json", json.dumps(manifest, indent=2) + "\n"), ("SHA256SUMS", sums)):
            temp = directory / (name + ".new")
            with temp.open("x", encoding="utf-8", newline="\n") as stream:
                stream.write(value)
            os.replace(temp, directory / name)
    else:
        if json.loads((directory / "release-manifest.json").read_text()) != manifest:
            raise ValueError("Manifest digest, size or commit mismatch")
        if (directory / "SHA256SUMS").read_text() != sums:
            raise ValueError("SHA256SUMS mismatch")
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("assemble", "manifest", "verify"))
    parser.add_argument("--version", required=True)
    parser.add_argument("--platform", choices=PLATFORMS)
    parser.add_argument("--commit")
    parser.add_argument("--directory", type=Path, default=BUILD / "release")
    parser.add_argument("--bins", type=Path, default=ROOT / "target/release")
    parser.add_argument("--desktop", type=Path, default=BUILD / "PFSDesktop")
    args = parser.parse_args()
    if not VERSION.fullmatch(args.version):
        parser.error("expected a version such as v0.1.0-preview.2")
    if args.action == "assemble":
        if not args.platform:
            parser.error("--platform required")
        assemble(args.platform, args.version, args.directory.resolve(), args.bins, args.desktop)
    else:
        if not args.commit:
            parser.error("--commit required")
        manifest = inventory(args.directory.resolve(), args.version, args.commit, write=args.action == "manifest")
        print(f'PASS {len(manifest["assets"])} platform artifacts, commit {args.commit}')


if __name__ == "__main__":
    main()
