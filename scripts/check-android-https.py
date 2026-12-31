"""Dedicated API 35 emulator rehearsal with synthetic MinIO and WsgiDAV data."""
import argparse
import contextlib
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
from pathlib import Path
import re
import ssl
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit
import wave

ROOT = Path(__file__).resolve().parents[1]
LAB_PACKAGE = "org.pfs.mobile.httpslab"


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ui = load("android_ui", "check-android.py")
lab = load("storage_lab", "storage-lab.py")


def tls_material(root):
    ca, cakey, cert, key = [root / n for n in ("ca.pem", "ca.key", "server.pem", "server.key")]
    devnull = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    subprocess.run(["openssl", "req", "-new", "-x509", "-nodes", "-newkey", "rsa:2048",
                    "-days", "2", "-subj", "/CN=PFS disposable HTTPS lab",
                    "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", cakey, "-out", ca],
                   check=True, **devnull)
    csr, ext = root / "server.csr", root / "server.ext"
    ext.write_text("basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    subprocess.run(["openssl", "req", "-new", "-nodes", "-newkey", "rsa:2048",
                    "-subj", "/CN=127.0.0.1", "-keyout", key, "-out", csr], check=True, **devnull)
    subprocess.run(["openssl", "x509", "-req", "-days", "2", "-in", csr, "-CA", ca,
                    "-CAkey", cakey, "-CAcreateserial", "-extfile", ext, "-out", cert],
                   check=True, **devnull)
    return ca, cert, key


@contextlib.contextmanager
def bridge(upstream, cert, key):
    origin = urlsplit(upstream)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            self.fetch()

        def do_HEAD(self):
            self.fetch()

        def fetch(self):
            ranged = self.headers.get("Range")
            tag = self.headers.get("If-Match")
            is_object = "/objects/" in self.path
            mode = self.server.mode if is_object else ""
            headers = dict(self.headers)
            if mode in ("full", "corrupt") and ranged:
                headers.pop("Range", None)
                headers.pop("range", None)
            resp = http.client.HTTPConnection(origin.hostname, origin.port, timeout=5)
            try:
                if mode == "revoked":
                    status, received, body = 403, [], b""
                elif mode == "redirect":
                    status, received, body = 307, [("Location", "https://127.0.0.1:9/forbidden")], b""
                else:
                    # Preserve the externally signed Host and exact path.
                    resp.request(self.command, self.path, headers=headers)
                    reply = resp.getresponse()
                    status, received, body = reply.status, reply.getheaders(), reply.read()
                    if mode == "corrupt" and body and not ranged:
                        body = body[:-1] + bytes([body[-1] ^ 1])
                    if mode == "bad-range":
                        received = [(k, "invalid" if k.lower() == "content-range" else v) for k, v in received]
                self.server.requests.append((self.command, self.path, ranged, tag, status, len(body)))
                self.send_response(status)
                for k, v in received:
                    if k.lower() not in ("connection", "transfer-encoding", "date", "server"):
                        self.send_header(k, v)
                if self.command == "GET" and not any(k.lower() == "content-length" for k, _ in received):
                    self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if self.command == "GET":
                    self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
                pass
            finally:
                resp.close()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(cert, key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    server.mode, server.requests = "", []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server, f"https://127.0.0.1:{server.server_port}/bucket/"
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


def call(*args, ca=None, error=None):
    env = {"PFS_STORAGE_AUTH": lab.AUTH, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}
    if ca:
        env.update(CURL_CA_BUNDLE=str(ca), SSL_CERT_FILE=str(ca))
    proc = subprocess.run(args, env=env, capture_output=True, timeout=75)
    data = json.loads(proc.stderr if error else proc.stdout or proc.stderr)
    assert (proc.returncode == 0 if error is None else proc.returncode != 0 and data["code"] == error), (
        proc.returncode, data)
    return data


def prepare(root):
    source, vault = root / "source", root / "vault"
    source.mkdir()
    vault.mkdir()
    key = root / "pfs-https-key.pfskey"
    wrong = root / "pfs-https-wrong.pfskey"
    wrong.write_bytes(b"1" * 64 + b"\n" + b"2" * 64 + b"\n")
    (source / "cloud-note.txt").write_text("PFS HTTPS verified plaintext\n")
    (source / "cloud-image.png").write_bytes(ui.solid_png((123, 32, 90)))
    # Synthetic silence to exercise random access independently of media rights.
    for name, seconds in (("cloud-audio.wav", 48), ("cloud-large.wav", 280)):
        with wave.open(str(source / name), "wb") as w:
            w.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
            w.writeframes(bytes(32000 * seconds))
    for i in range(31):
        (source / f"zzz-{i:02}.txt").write_text(f"sample {i}\n")
    pfs = (lab.BIN / "pfs", "--home", root / "catalog")
    source_id = call(*pfs, "add", source)["root"]
    call(*pfs, "vault-init", vault, key)
    point = call(*pfs, "capture", source_id, vault, key)["point"]
    return source, vault, point, key, wrong


def push(path, files):
    dest = f"/sdcard/Download/{path.name}"
    assert dest not in files
    # Delete or modify only synthetic files created in this process.
    assert ui.shell("sh", "-c", f"test ! -e {dest} && echo free").strip() == b"free"
    files.append(dest)
    ui.adb("push", str(path), dest)
    ui.shell("am", "broadcast", "-a", "android.intent.action.MEDIA_SCANNER_SCAN_FILE",
             "-d", "file://" + dest)


def app(package):
    ui.PKG = package
    ui.ACTIVITY = package + "/org.pfs.mobile.MainActivity"
    ui.restart()
    ui.tap("云端直读")


def select_pin(path, code, message="请核对服务地址"):
    ui.tap("桌面校验码")
    ui.shell("input", "text", code)
    ui.shell("input", "keyevent", "KEYCODE_BACK")
    ui.tap("选择直读描述")
    ui.picker(path.name)
    ui.wait(message, True)


def unlock(plugin, key, fallback=False, secret="synthetic", message="第 1–30 项 · HTTPS 只读"):
    ui.tap("选择密钥")
    ui.picker(key.name)
    ui.tap("访问密钥 ID" if plugin == "s3" else "用户名")
    ui.shell("input", "text", "example")
    ui.tap("访问密钥" if plugin == "s3" else "密码")
    ui.shell("input", "text", secret)
    ui.shell("input", "keyevent", "KEYCODE_BACK")
    if fallback:
        ui.tap("区间读取不可用时", True)
    ui.tap("连接")
    ui.wait(message, True)


def close_preview():
    ui.shell("input", "keyevent", "KEYCODE_BACK")


def object_reads(proxy):
    return [r for r in proxy.requests if r[0] == "GET" and "/objects/" in r[1]]


def lab_installed():
    return f"package:{LAB_PACKAGE}".encode() in ui.shell(
        "pm", "list", "packages", LAB_PACKAGE).splitlines()


def check(plugin, proxy, pin, code, key, wrong, apk, fallback_checks, reject_private_ca):
    if reject_private_ca:
        # The unmodified APK must reject the private lab CA.
        app("org.pfs.mobile")
        select_pin(pin, code)
        unlock(plugin, key, message="无法验证 HTTPS 证书")
        ui.shell("am", "force-stop", ui.PKG)
    ui.adb("install", "-r", str(apk))
    app(LAB_PACKAGE)
    select_pin(pin, "0" * 64, "校验码不匹配")
    select_pin(pin, code)
    unlock(plugin, key, secret="incorrect", message="存储服务拒绝访问")
    unlock(plugin, wrong, message="恢复密钥格式不正确")
    unlock(plugin, key)
    ui.tap("下一页")
    ui.wait("第 31–35 项 · HTTPS 只读")
    ui.tap("上一页")
    ui.tap("搜索路径")
    ui.shell("input", "text", "cloud")
    ui.shell("input", "keyevent", "KEYCODE_BACK")
    ui.wait("第 1–4 项 · HTTPS 只读")
    proxy.requests.clear()
    ui.tap("cloud-note.txt", True)
    ui.wait("PFS HTTPS verified plaintext", True)
    close_preview()
    ui.tap("cloud-image.png", True)
    ui.wait("云端 · 只读预览")
    close_preview()
    ui.tap("cloud-audio.wav", True)
    ui.wait("云端 · 可播放")
    ui.tap("播放进度")
    ui.wait("播放位置：2", True)
    play = ui.wait("播放")
    ui.tap_node(play, "play")
    time.sleep(2.5)
    ui.tap_node(play, "pause")
    pos = ui.wait("播放位置：", True).get("text")
    assert 24 < int(re.search(r"：(\d+) 秒", pos).group(1)) < 48, pos
    close_preview()
    reads = object_reads(proxy)
    assert reads and all(r[2] and r[3] and r[4] == 206 for r in reads), reads
    assert any(not r[2].startswith("bytes=0-") and r[5] > 65536 for r in reads), reads
    for read in reads:
        start, end = map(int, re.fullmatch(r"bytes=(\d+)-(\d+)", read[2]).groups())
        assert read[5] == end - start + 1 <= 32 + 5 * (65_536 + 16), read
    print(f"PASS {plugin} TLS, text, image, WAV seek/play, {len(reads)} verified 206 responses, "
          f"{sum(r[5] for r in reads)} ciphertext bytes including decoder read-ahead", flush=True)

    for mode, message in (("revoked", "存储服务拒绝访问"), ("bad-range", "云端响应与预期不符"),
                          ("redirect", "已拒绝服务重定向"), ("full", "服务未提供可验证的区间读取")):
        proxy.mode = mode
        proxy.requests.clear()
        ui.tap("cloud-note.txt", True)
        ui.wait(message, True)
        close_preview()
        assert not any(r[2] is None for r in object_reads(proxy)), (mode, proxy.requests)
    proxy.mode = ""
    if fallback_checks:
        ui.tap("锁定")
        unlock(plugin, key, fallback=True)
        for mode, message in (("corrupt", "完整性检查失败"), ("full", "PFS HTTPS verified plaintext")):
            proxy.mode = mode
            ui.tap("cloud-note.txt", True)
            ui.wait(message, True)
            close_preview()
        proxy.requests.clear()
        ui.tap("cloud-large.wav", True)
        ui.wait("整件下载超出本次连接", True)
        close_preview()
        assert all(r[2] for r in object_reads(proxy)), proxy.requests
    proxy.mode = ""
    # Disconnect exactly this test forwarder. Do not change global device networking.
    port = proxy.server_port
    ui.adb("reverse", "--remove", f"tcp:{port}")
    ui.tap("cloud-note.txt", True)
    ui.wait("存储服务暂不可达", True)
    close_preview()

    ui.adb("reverse", "--no-rebind", f"tcp:{port}", f"tcp:{port}")
    ui.tap("cloud-audio.wav", True)
    ui.wait("云端 · 可播放")
    ui.tap("播放")
    ui.shell("input", "keyevent", "KEYCODE_HOME")
    ui.open_app()
    if ui.find("选择直读描述") is None:
        ui.tap("云端直读")
    assert ui.find("cloud-note.txt", True) is None
    assert ui.wait("锁定").get("enabled") == "false"
    # The UI assertion below waits for the activity itself. Do not wait for
    # Android's launch metrics after force-stopping an active media session.
    ui.shell("am", "force-stop", ui.PKG)
    ui.shell("am", "start", "-n", ui.ACTIVITY)
    ui.tap("云端直读")
    ui.wait("请输入桌面校验码，再选择可信直读描述")
    # Explicitly pin just the note. Prove that opening the cache on a cold
    # start needs only the recovery key, with the HTTPS route disconnected.
    select_pin(pin, code)
    unlock(plugin, key)
    ui.tap("cloud-note.txt", True)
    ui.wait("PFS HTTPS verified plaintext", True)
    ui.tap("离线保留")
    ui.wait("保留供离线查看？")
    ui.tap("下载并保留")
    ui.wait("已保留加密文件", True)
    ui.adb("reverse", "--remove", f"tcp:{port}")
    ui.restart()
    ui.tap("离线恢复点")
    ui.wait("离线缓存已固定 · 已锁定")
    ui.tap("选择密钥")
    ui.picker(key.name)
    ui.wait("1/35 个文件已缓存", True)
    ui.tap("cloud-note.txt", True)
    ui.wait("PFS HTTPS verified plaintext", True)
    close_preview()
    ui.tap("cloud-image.png", True)
    ui.wait("这个文件未缓存，离线不可读")
    ui.tap("释放缓存")
    ui.tap("释放")
    ui.wait("已释放此设备的离线缓存")
    print(f"PASS {plugin} explicit single-file pin, restart with route removed, missing file and eviction")
    print(f"PASS {plugin} denial, invalid range, redirect, bounded opt-in fallback as applicable, "
          "disconnect, background lock during playback and restart lock", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adb", default="adb")
    parser.add_argument("--port", type=int, default=5037)
    parser.add_argument("--serial", required=True)
    parser.add_argument("--minio", required=True, type=lambda s: Path(s).resolve())
    parser.add_argument("--prepared-lab", type=lambda s: Path(s).resolve(),
                        help="use a staged laboratory APK and CA from the same directory")
    parser.add_argument("--plugin", choices=("s3", "webdav"), action="append")
    ui.p = parser.parse_args()
    assert re.fullmatch(r"emulator-\d+", ui.p.serial)
    assert ui.shell("getprop", "ro.kernel.qemu").strip() == b"1"
    assert ui.shell("getprop", "ro.build.version.sdk").strip() == b"35"
    assert not lab_installed(), "Remove a previous synthetic HTTPS lab install first."
    (ROOT / ".local-dev").mkdir(exist_ok=True)
    files = []
    with tempfile.TemporaryDirectory(prefix="android-https-", dir=ROOT / ".local-dev") as temp:
        root = Path(temp)
        if ui.p.prepared_lab:
            ca, cert, tls_key = [ui.p.prepared_lab / n for n in ("ca.pem", "server.pem", "server.key")]
            stage = ui.p.prepared_lab / "stage"
        else:
            ca, cert, tls_key = tls_material(root)
            stage = root / "stage"
            stage.mkdir()
            subprocess.run(["bash", ROOT / "scripts/build-android-https-lab.sh", ca, stage], check=True, timeout=120)
        apk = stage / "app/build/outputs/apk/debug/app-debug.apk"
        assert apk.is_file(), apk
        ui.adb("install", "-r", str(ROOT / "dist/PFS-Android-debug.apk"))
        ui.shell("input", "keyevent", "KEYCODE_WAKEUP")
        ui.shell("wm", "dismiss-keyguard")
        source, vault, point, key, wrong = prepare(root)
        before = {
            f.name: hashlib.sha256(f.read_bytes()).hexdigest() for f in source.iterdir()}
        try:
            for fixture in (key, wrong):
                push(fixture, files)
            for i, plugin in enumerate(dict.fromkeys(ui.p.plugin or ("s3", "webdav"))):
                area = root / plugin
                for folder in ("probe", "objects", "points"):
                    (area / "bucket/test" / folder).mkdir(parents=True)
                def command(url):
                    binding = area / ("https.json" if url.startswith("https:") else "local.json")
                    binding.write_text(json.dumps({"instance": plugin, "root": url,
                                                   "prefix": "test", "region": "us-east-1", "plugin": plugin}))
                    return lab.BIN / "pfs-storage", "--binding", binding
                with lab.serve(plugin, area, ui.p.minio if plugin == "s3" else None) as upstream:
                    assert call(*command(upstream), "publish", vault, key, point,
                                "--initialize", "--allow-test-writes")["verified"]
                    with bridge(upstream, cert, tls_key) as (proxy, endpoint):
                        port = proxy.server_port
                        pin = root / f"pfs-https-{plugin}.json"
                        code = call(*command(endpoint), "online-pin", key, point, pin, ca=ca)["trust_code"]
                        pin_json = json.loads(pin.read_bytes())
                        assert set(pin_json) == {"schema", "plugin", "endpoint", "region", "point", "header", "manifest"}
                        assert pin_json["endpoint"] == endpoint + "test/"
                        push(pin, files)
                        ui.adb("reverse", "--no-rebind", f"tcp:{port}", f"tcp:{port}")
                        try:
                            check(plugin, proxy, pin, code, key, wrong, apk, plugin == "webdav", i == 0)
                        finally:
                            if f"tcp:{port}" in ui.adb("reverse", "--list").decode():
                                ui.adb("reverse", "--remove", f"tcp:{port}")
            assert before == {f.name: hashlib.sha256(f.read_bytes()).hexdigest() for f in source.iterdir()}
        finally:
            if lab_installed():
                ui.adb("uninstall", LAB_PACKAGE)
            if files:
                ui.shell("rm", "-f", *files)


if __name__ == "__main__":
    main()
