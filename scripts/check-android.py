"""UI regression for a dedicated English API 35 emulator and synthetic data."""
import argparse
import re
import shlex
import struct
import subprocess
from pathlib import Path
import tempfile
import time
import xml.etree.ElementTree as ET
import zlib

ROOT = Path(__file__).resolve().parents[1]
def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--adb', default='adb')
    parser.add_argument('--port', default=5037, type=int)
    parser.add_argument('--serial', required=True)
    parser.add_argument('--apk', type=Path, default=ROOT / 'dist/PFS-Android-debug.apk')
    parser.add_argument('--keep-installed', action='store_true')
    parser.add_argument('--media', action='store_true', help='also test Android 15 selected-photo authorization')
    parser.add_argument('--offline', action='store_true', help='also exercise the encrypted offline preview')
    parser.add_argument('--offline-only', action='store_true', help='run only the encrypted offline preview')
    return parser.parse_args()


PKG = 'org.pfs.mobile'
ACTIVITY = PKG + '/.MainActivity'
BASE = '/sdcard/Documents/PFS-M0-Tests'
MEDIA = '/sdcard/Pictures/PFS-M0-Lab'
XML = '/data/local/tmp/pfs-window.xml'
SELECTED = 'android.permission.READ_MEDIA_VISUAL_USER_SELECTED'


def adb(*args):
    return subprocess.check_output([p.adb, '-P', str(p.port), '-s', p.serial, *args], timeout=60)


def shell(*args):
    return adb('shell', shlex.join(args))


def nodes():
    shell('uiautomator', 'dump', XML)
    return list(ET.fromstring(shell('cat', XML)).iter('node'))


def find(label, use_substring=False):
    for n in nodes():
        for k in ('text', 'content-desc', 'resource-id'):
            val = n.get(k, '')
            if label in val if use_substring else label == val:
                return n
    return None


def wait(label, substring=False):
    for _ in range(5):
        n = find(label, substring)
        if n is not None:
            return n
        time.sleep(.3)
    labels = [n.get('text') or n.get('content-desc') for n in nodes()
              if n.get('text') or n.get('content-desc')]
    raise AssertionError(f'{label!r} absent, visible labels: {labels}')


def tap(label, substring=False):
    tap_node(wait(label, substring), label)


def tap_node(b, label):
    assert b.get('enabled') == 'true', (label, b.attrib)
    x, y, x2, y2 = map(int, re.findall(r'[0-9]+', b.get('bounds', '')))
    shell('input', 'tap', str((x + x2)//2), str((y + y2)//2))


def open_app():
    # The caller waits for the required control. Waiting for launch metrics
    # can block after switching away from a media activity on API 35.
    shell('am', 'start', '-n', ACTIVITY)


def restart():
    # DocumentsUI can stay foreground when its caller was force-stopped
    # during a failed test. Leave that independent task before relaunching.
    if any(n.get('package', '').endswith('.documentsui') for n in nodes()):
        shell('input', 'keyevent', 'KEYCODE_BACK')
    shell('am', 'force-stop', PKG)
    shell('input', 'keyevent', 'KEYCODE_HOME')
    open_app()


def solid_png(rgb):
    def chunk(key, data):
        return struct.pack('>I', len(data)) + key + data + struct.pack('>I', zlib.crc32(key + data))
    return (b'\x89PNG\r\n\x1a\n'
            + chunk(b'IHDR', struct.pack('>IIBBBBB', 48, 48, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress((b'\x00' + bytes(rgb) * 48) * 48))
            + chunk(b'IEND', b''))


def source_hashes(path):
    return sorted(shell('find', path, '-type', 'f', '-exec', 'sha256sum', '{}', ';').splitlines())


def check_media():
    with tempfile.TemporaryDirectory() as tmp:
        shell('mkdir', '-p', MEDIA)
        names = ('pfs-media-amber.png', 'pfs-media-teal.png')
        for name, rgb in zip(names, ((204, 132, 0), (0, 141, 139)), strict=True):
            file = Path(tmp) / name
            file.write_bytes(solid_png(rgb))
            adb('push', str(file), f'{MEDIA}/{name}')
            shell('am', 'broadcast', '-a', 'android.intent.action.MEDIA_SCANNER_SCAN_FILE',
                  '-d', f'file://{MEDIA}/{name}')
        for _ in range(20):
            records = shell('content', 'query', '--uri', 'content://media/external/images/media',
                            '--projection', '_display_name').decode()
            if all(name in records for name in names):
                break
            time.sleep(.25)
        else:
            raise AssertionError('The media scanner did not import both fixtures.')
    before = source_hashes(MEDIA)
    assert len(before) == 2, 'The fixture album must only contain the two generated samples.'
    tap('照片与视频')
    tap('Allow limited access')
    wait('Select photos and videos you allow this app to access')
    tiles = [n for n in nodes() if n.get('content-desc', '').startswith('Photo taken on')
             and n.get('clickable') == 'true']
    assert len(tiles) == 2, 'Use a dedicated emulator with only the two fixture photos.'
    tap_node(tiles[0], 'first photo')
    tap('Allow (1)')
    wait('照片与视频 · 仅系统允许的部分')
    wait('第 1–1 项 · 只读')
    visible = [i for i in names if find(i, True) is not None]
    assert len(visible) == 1, visible
    grants = shell('dumpsys', 'package', PKG).decode()
    assert f'{SELECTED}: granted=true' in grants
    for kind in ('IMAGES', 'VIDEO'):
        assert f'android.permission.READ_MEDIA_{kind}: granted=false' in grants
    restart()
    wait('第 1–1 项 · 只读')
    wait(visible[0], True)
    shell('pm', 'revoke', PKG, SELECTED)
    # Reset prompt history so a second lab run can choose a fresh subset.
    for permission in (SELECTED, 'android.permission.READ_MEDIA_IMAGES', 'android.permission.READ_MEDIA_VIDEO'):
        shell('pm', 'clear-permission-flags', PKG, permission, 'user-set', 'user-fixed')
    restart()
    wait('媒体访问已暂停。请重新授权')
    assert all(find(n, True) is None for n in names)
    assert before == source_hashes(MEDIA)
    print('PASS selected photo only, no broad grant, process restart, Android revocation, source hashes')


def picker(name):
    # Wait for the new activity, not the disabled UI of its caller.
    wait('Show roots')
    # MediaStore can update Recent shortly after the picker is visible.
    for _ in range(3):
        row = find(name)
        if row is not None:
            tap_node(row, name)
            return
    # The picker may retain its previous view. Use the local Downloads
    # root and scroll the file list when the fixture is below the fold.
    tap('Show roots')
    downloads = next((node for node in nodes() if node.get('text') == 'Downloads'
                      and node.get('enabled') == 'true'), None)
    if downloads is not None:
        page = nodes()
        parents = {child: parent for parent in page for child in parent}
        target = next((node for node in page if node.get('text') == 'Downloads'), None)
        while target is not None and target.get('clickable') != 'true':
            target = parents.get(target)
        tap_node(target if target is not None else downloads, 'Downloads')
    for _ in range(8):
        page = nodes()
        row = next((node for node in page if node.get('text') == name), None)
        if row is not None:
            tap_node(row, name)
            return
        area = next((node for node in page if node.get('scrollable') == 'true'), None)
        if area is None:
            break
        x1, y1, x2, y2 = map(int, re.findall(r'\d+', area.get('bounds', '')))
        x = (x1 + x2) // 2
        h = y2 - y1
        shell('input', 'swipe', str(x), str(y1 + 4 * h // 5), str(x), str(y1 + h // 5), '250')
    labels = [n.get('text') or n.get('content-desc') for n in nodes()
              if n.get('text') or n.get('content-desc')]
    raise AssertionError(f'Picker could not find {name!r}, visible labels: {labels}')


def check_offline():
    from hashlib import sha256
    import json
    import wave

    engine, restore = (ROOT / 'target/release' / n for n in ('pfs', 'pfs-restore'))
    assert engine.is_file() and restore.is_file(), 'Build the release tools before --offline.'
    remote = '/sdcard/Download'
    private = 'no_backup/offline-preview-v1'

    def run(*cmd):
        return json.loads(subprocess.check_output([str(arg) for arg in cmd], timeout=30))

    def import_pack(name, code, message='已核验并保留加密包'):
        tap('桌面校验码')
        shell('input', 'text', code)
        shell('input', 'keyevent', 'KEYCODE_BACK')
        tap('导入并保留')
        picker(name)
        wait(message, True)

    def unlock(name='pfs-m1-recovery.pfskey'):
        tap('选择密钥')
        picker(name)

    def evict():
        tap('释放缓存')
        tap('释放')
        wait('已释放此设备的离线缓存')

    def offline():
        tap('离线恢复点')
        wait('离线恢复点')

    def local_hashes(source):
        return {f.name: sha256(f.read_bytes()).hexdigest() for f in source.iterdir()}

    with tempfile.TemporaryDirectory() as tmp:
        lab = Path(tmp).resolve()
        source, vault, catalog = (lab / n for n in ('source', 'vault', 'catalog'))
        source.mkdir()
        vault.mkdir()
        key = lab / 'pfs-m1-recovery.pfskey'
        wrong = lab / 'pfs-m1-bad.pfskey'
        wrong.write_bytes(b'1' * 64 + b'\n' + b'2' * 64 + b'\n')
        image = 'sample-image.png'
        audio = 'sample-audio.wav'
        note = 'sample-note.txt'
        (source / image).write_bytes(solid_png((34, 116, 182)))
        (source / note).write_text('PFS plaintext stays in memory\n', encoding='utf8')
        # Silence, long enough for an actual seek across several encryption blocks.
        with wave.open(str(source / audio), 'wb') as w:
            w.setparams((1, 2, 16000, 0, 'NONE', 'not compressed'))
            w.writeframes(bytes(32000 * 48))
        for i in range(32):
            (source / f'zzz-{i:02}.txt').write_text(f'row {i}\n', encoding='utf8')
        before_local = local_hashes(source)
        cli = (engine, '--home', catalog)
        root = run(*cli, 'add', source)['root']
        run(*cli, 'vault-init', vault, key)
        point = run(*cli, 'capture', root, vault, key)['point']
        recovery = (restore, '--vault', vault, '--key', key)
        manifest = run(*recovery, 'inspect', point)
        by_name = {Path(path).name: entry['asset'] for entry in manifest['entries'] for path in entry['paths']}
        subset = lab / 'pfs-m1-some.pfsbundle'
        corrupt = lab / 'pfs-m1-damaged.pfsbundle'
        index = lab / 'pfs-m1-catalog.pfsbundle'
        info = run(*recovery, 'offline-bundle', point, subset,
                   '--asset', by_name[audio], '--asset', by_name[image], '--asset', by_name[note])
        meta = run(*recovery, 'offline-bundle', point, index, '--metadata-only')
        assert info['assets'] == 35 and info['available_assets'] == 3 and meta['available_assets'] == 0
        data = bytearray(subset.read_bytes())
        data[-1] ^= 1
        corrupt.write_bytes(data)
        fixtures = (wrong, key, subset, corrupt, index)
        paths = [f'{remote}/{f.name}' for f in fixtures]
        large_name = 'pfs-m1-oversized.pfsbundle'
        large = f'{remote}/{large_name}'
        if shell('sh', '-c', 'for f in /sdcard/Download/pfs-m1-*; do [ ! -e "$f" ] || echo present; done').strip():
            raise SystemExit('Remove only the old pfs-m1-* synthetic lab files before rerunning.')
        before_airplane = shell('settings', 'get', 'global', 'airplane_mode_on').strip()
        try:
            shell('input', 'keyevent', 'KEYCODE_WAKEUP')
            shell('wm', 'dismiss-keyguard')
            for fixture, path in zip(fixtures, paths, strict=True):
                adb('push', str(fixture), path)
                shell('am', 'broadcast', '-a', 'android.intent.action.MEDIA_SCANNER_SCAN_FILE',
                      '-d', f'file://{path}')
            before_remote = shell('sha256sum', *paths)
            restart()
            offline()
            if find('离线缓存已固定 · 已锁定') is not None:
                # Refuse to touch a pre-existing pin even on the lab image.
                raise AssertionError('The test needs a dedicated emulator with an empty offline cache.')
            wait('从系统文件选择器导入一个加密包')
            # Recover a half-copy left by a process death. It must not be a pin.
            shell('run-as', PKG, 'touch', f'{private}/.import-part')
            restart()
            offline()
            wait('从系统文件选择器导入一个加密包')
            assert b'.import-part' not in shell('run-as', PKG, 'ls', '-a', private)
            shell('truncate', '-s', str(256 * 1024 * 1024 + 1), large)
            shell('am', 'broadcast', '-a', 'android.intent.action.MEDIA_SCANNER_SCAN_FILE',
                  '-d', f'file://{large}')
            import_pack(large_name, info['trust_code'], '离线包超出 256 MiB 上限')
            assert not shell('run-as', PKG, 'ls', '-A', private).strip()
            import_pack(subset.name, '0' * 64, '校验码不匹配')
            import_pack(corrupt.name, info['trust_code'], '完整性检查失败')
            import_pack(index.name, meta['trust_code'])
            unlock()
            wait('0/35 个文件已缓存', True)
            tap(note, True)
            wait('这个文件未缓存，离线不可读')
            evict()

            shell('cmd', 'connectivity', 'airplane-mode', 'enable')
            assert shell('settings', 'get', 'global', 'airplane_mode_on').strip() == b'1'
            import_pack(subset.name, info['trust_code'])
            assert wait('导入并保留').get('enabled') == 'false'
            unlock(wrong.name)
            wait('恢复密钥格式不正确，或不属于此库')
            unlock()
            wait('3/35 个文件已缓存', True)
            wait('第 1–30 项 · 离线只读')
            tap('下一页')
            wait('第 31–35 项 · 离线只读')
            tap('上一页')
            tap('搜索路径')
            shell('input', 'text', 'sample')
            shell('input', 'keyevent', 'KEYCODE_BACK')
            wait('第 1–3 项 · 离线只读')
            tap(image, True)
            wait('已缓存 · 只读预览')
            shell('input', 'keyevent', 'KEYCODE_BACK')
            tap(note, True)
            wait('PFS plaintext stays in memory', True)
            shell('input', 'keyevent', 'KEYCODE_BACK')
            tap(audio, True)
            wait('已缓存 · 可播放')
            wait('播放位置：0 秒 / 48 秒')
            seek = wait('播放进度')
            tap_node(seek, 'seek bar')
            position = wait('播放位置：2', True)
            before_play = int(re.search(r'：(\d+) 秒', position.get('text')).group(1))
            play = wait('播放')
            tap_node(play, 'play')
            # UI Automator waits for an idle accessibility window. The
            # player refreshes its progress while playing, so pause at the
            # same fixed control before taking another UI snapshot.
            time.sleep(3)
            tap_node(play, 'pause')
            position = wait('播放位置：', True)
            after_play = int(re.search(r'：(\d+) 秒', position.get('text')).group(1))
            assert before_play < after_play < 48, (before_play, after_play)
            tap_node(play, 'resume before background')
            shell('input', 'keyevent', 'KEYCODE_HOME')
            open_app()
            if find('离线缓存已固定 · 已锁定') is None:
                offline()
            wait('离线缓存已固定 · 已锁定')
            assert find(note, True) is None
            restart()
            offline()
            wait('离线缓存已固定 · 已锁定')
            assert find(note, True) is None
            unlock()
            wait('3/35 个文件已缓存', True)
            tap('锁定')
            wait('已锁定。重新查看需要密钥')
            stored = shell('run-as', PKG, 'ls', '-A', private).decode().splitlines()
            assert stored == [info['trust_code'] + '.pfsbundle'], stored
            actual = shell('run-as', PKG, 'sha256sum', private + '/' + stored[0]).split()[0].decode()
            assert actual == sha256(subset.read_bytes()).hexdigest()
            evict()
            assert not shell('run-as', PKG, 'ls', '-A', private).strip()
            assert shell('sha256sum', *paths) == before_remote
            assert local_hashes(source) == before_local
            print('PASS detached code, corrupt ciphertext rejection, metadata-only missing content, cache pin, wrong key, flight mode, search/pages, PNG/text/WAV seek and play, background lock during playback, restart lock, explicit eviction and unchanged sources')
        finally:
            shell('am', 'force-stop', PKG)
            # Only synthetic fixtures from this run can name a state file
            # here, even when a test fails after pinning.
            shell('run-as', PKG, 'rm', '-f', f"{private}/{info['trust_code']}.pfsbundle",
                  f"{private}/{meta['trust_code']}.pfsbundle")
            shell('cmd', 'connectivity', 'airplane-mode', 'enable' if before_airplane == b'1' else 'disable')
            shell('rm', '-f', *paths, large)


def main():
    global p
    p = arguments()
    assert re.fullmatch(r'emulator-\d+', p.serial), 'Only a dedicated Android emulator is supported'
    assert shell('getprop', 'ro.kernel.qemu').strip() == b'1'
    assert shell('getprop', 'ro.build.version.sdk').strip() == b'35'
    apk = p.apk
    if p.offline_only:
        assert p.keep_installed or not shell('pm', 'path', PKG).strip(), 'Pass --keep-installed to reuse the lab install.'
        adb('install', '-r', str(apk))
        check_offline()
        raise SystemExit(0)

    with tempfile.TemporaryDirectory() as tmp:
        files = Path(tmp)
        for i in range(62):
            (files / f'fixture-{i:03}.txt').write_text(f'fixture-{i}\n')
        nested = files / '子目录'
        nested.mkdir()
        (nested / 'child-note.txt').write_text('nested\n')
        app_installed = bool(shell('pm', 'path', PKG).strip())
        if app_installed and not p.keep_installed:
            raise SystemExit('Use a dedicated clean emulator, or pass --keep-installed to reuse the lab install.')
        shell('mkdir', '-p', BASE)
        adb('push', f'{files}/.', BASE)
        before = source_hashes(BASE)
        adb('install', '-r', str(apk))
        open_app()
        if find('已授权文件夹') is None:
            tap('选择文件夹')
            if find('Documents') is not None and find('PFS-M0-Tests') is None:
                tap('Documents')
            if find('Files in PFS-M0-Tests') is None:
                tap('PFS-M0-Tests')
            tap('USE THIS FOLDER')
            tap('ALLOW')
        wait('第 1–30 项 · 只读')
        tap('子目录', True)
        wait('child-note.txt', True)
        tap('返回上层')
        wait('第 1–30 项 · 只读')
        tap('下一页')
        wait('第 31–60 项 · 只读')
        wait('fixture-029.txt', True)
        tap('下一页')
        wait('第 61–63 项 · 只读')
        wait('fixture-061.txt', True)
        assert wait('下一页').get('enabled') == 'false'
        tap('搜索文件名')
        shell('input', 'text', 'fixture-061')
        shell('input', 'keyevent', 'KEYCODE_BACK')
        wait('第 1–1 项 · 只读')
        wait('fixture-061.txt', True)

        shell('input', 'keyevent', 'KEYCODE_HOME')
        open_app()
        wait('fixture-061.txt', True)
        restart()
        wait('第 1–30 项 · 只读')
        granted = shell('dumpsys', 'activity', 'permissions').decode()
        assert re.search(r'UriPermission\{[^\n]*PFS-M0-Tests[^\n]*\n'
                         r'[^\n]*targetPkg=org\.pfs\.mobile\n[^\n]*persisted=0x1\b', granted), granted
        tap('断开文件夹')
        wait('请选择文件夹，或授权查看照片与视频')
        grants = shell('dumpsys', 'activity', 'permissions').decode()
        assert not re.search(r'UriPermission\{[^\n]*PFS-M0-Tests[^\n]*\n'
                             r'[^\n]*targetPkg=org\.pfs\.mobile\n[^\n]*persisted=0x[1-9a-f]', grants), grants
        restart()
        wait('请选择文件夹，或授权查看照片与视频')
        assert find('fixture-', True) is None
        assert before == source_hashes(BASE)
        print('PASS SAF read-only grant, child navigation, stable pages, filtered page, foreground refresh, process restart, release and source hashes')
        if p.media:
            check_media()
        if p.offline:
            check_offline()


if __name__ == "__main__":
    main()
