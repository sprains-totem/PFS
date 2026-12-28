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
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--adb', default='adb')
parser.add_argument('--port', default=5037, type=int)
parser.add_argument('--serial', required=True)
parser.add_argument('--keep-installed', action='store_true')
parser.add_argument('--media', action='store_true', help='also test Android 15 selected-photo authorization')
p = parser.parse_args()
assert re.fullmatch(r'emulator-\d+', p.serial), 'Only a dedicated Android emulator is supported'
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
    raise AssertionError(f'{label!r} absent')


def tap(label, substring=False):
    tap_node(wait(label, substring), label)


def tap_node(b, label):
    assert b.get('enabled') == 'true', (label, b.attrib)
    x, y, x2, y2 = map(int, re.findall(r'[0-9]+', b.get('bounds', '')))
    shell('input', 'tap', str((x + x2)//2), str((y + y2)//2))


def open_app():
    shell('am', 'start', '-W', '-n', ACTIVITY)


def restart():
    shell('am', 'force-stop', PKG)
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


assert shell('getprop', 'ro.kernel.qemu').strip() == b'1'
assert shell('getprop', 'ro.build.version.sdk').strip() == b'35'
with tempfile.TemporaryDirectory() as tmp:
    files = Path(tmp)
    apk = ROOT / 'dist/PFS-Android-debug.apk'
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
