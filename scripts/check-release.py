"""Exercise release inventory and fail-closed packaging with synthetic payloads."""
from pathlib import Path
import runpy
import tempfile

pkg = runpy.run_path(str(Path(__file__).with_name("package-release.py")))
version = "v0.1.0-preview.2"
inventory = pkg["inventory"]


def refused(func, *args):
    try:
        func(*args)
    except ValueError:
        return
    raise AssertionError(f"Unexpected acceptance: {func.__name__}")


with tempfile.TemporaryDirectory() as tmp:
    repo = Path(tmp)
    files = [repo / name for name in pkg["assets"](version)]
    for i, path in enumerate(files):
        path.write_bytes(f"payload-{i}".encode())
    for n in (40, 64):
        sha = "a" * n
        generated = inventory(repo, version, sha, True)
        assert inventory(repo, version, sha) == generated
        refused(inventory, repo, version, "b" * n)
        refused(inventory, repo, version, sha[:-1], True)
    item = files[0]
    original = item.read_bytes()
    item.write_bytes(original[::-1])
    refused(inventory, repo, version, sha)
    item.write_bytes(b"")
    refused(inventory, repo, version, sha, True)
    item.unlink()
    refused(inventory, repo, version, sha, True)
    item.write_bytes(original)
    (repo / "unknown").touch()
    refused(inventory, repo, version, sha, True)
    (repo / "unknown").unlink()
    (repo / "SHA256SUMS").write_bytes(b"bogus")
    refused(inventory, repo, version, sha)
    if pkg["os"].name != "nt":
        item.unlink()
        item.symlink_to(files[1])
        refused(inventory, repo, version, sha, True)
        item.unlink()
        item.symlink_to(repo.parent, target_is_directory=True)
        refused(pkg["validate_bundle"], repo)
        item.unlink()
        item.write_bytes(bytes.fromhex("7f454c460201") + bytes(12) + bytes.fromhex("3e00"))
        item.chmod(0o755)
        pkg["check_executable"](item, "Linux-x64")
        for platform in ("macOS-x64", "Linux-arm64", "Windows-x64"):
            refused(pkg["check_executable"], item, platform)
    (repo / "PAT.txt").touch()
    refused(pkg["validate_bundle"], repo)
print("PASS inventory, Git SHA-1/SHA-256, substitution, missing/extra files and bundle safety")
