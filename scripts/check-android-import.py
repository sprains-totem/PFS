"""SAF to frozen Android request, explicit public ZIP, CLI import and detached restore."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import tempfile
import uuid
import zipfile

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('ui', ROOT / 'scripts/check-android.py')
ui = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ui)
PRIVATE = 'no_backup/imports-v1'


def invoke(exe, *args, data=None):
    run = subprocess.run([str(exe), *map(str, args)], input=data, capture_output=True, timeout=60)
    assert run.returncode == 0, (run.returncode, run.stderr)
    return json.loads(run.stdout)


def replay(lab, path, source, request, binaries):
    with zipfile.ZipFile(path) as archive:
        assert sorted(archive.namelist()) == ['payload.bin', 'request.json']
        assert archive.read('request.json') == request
        payload = lab / 'payload.bin'
        payload.write_bytes(archive.read('payload.bin'))
        assert payload.read_bytes() == source
    home, vault, key = lab / 'catalog', lab / 'vault', lab / 'key'
    vault.mkdir()
    cli = (binaries / 'pfs', '--home', home)
    invoke(*cli, 'vault-init', vault, key)
    command = (*cli, 'import', vault, key)
    receipt = invoke(*command, '--source', payload, data=request)
    expected = json.loads(request)
    assert receipt['status'] == 'committed_local' and receipt['op_id'] == expected['op_id']
    assert receipt['sha256'] == expected['sha256'] and receipt['size'] == len(source)
    assert invoke(*command, '--source', payload, data=request) == receipt
    payload.unlink()
    assert invoke(*command, data=request) == receipt
    out = lab / 'restore'
    out.mkdir()
    invoke(binaries / 'pfs-restore', '--vault', vault, '--key', key, 'export', receipt['point'], out)
    assert (out / 'files/import' / receipt['asset'] / expected['name']).read_bytes() == source
    print('PASS exported five-field request, idempotent CLI import, detached readback and original bytes')


def private(*args):
    return ui.shell('run-as', ui.PKG, *args)


def jobs():
    names = private('ls', '-A', PRIVATE).decode().splitlines()
    for name in names:
        assert str(uuid.UUID(name)) == name
    return set(names)


def select(name):
    ui.tap('选择文档')
    ui.picker(name)
    ui.wait('已在本机受理 · accepted_local')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--serial', required=True)
    parser.add_argument('--adb', default='adb')
    parser.add_argument('--port', type=int, default=5037)
    parser.add_argument('--apk', type=Path, default=ROOT / 'dist/PFS-Android-debug.apk')
    parser.add_argument('--bins', type=Path, default=ROOT / 'target/release')
    ui.p = parser.parse_args()
    assert re.fullmatch(r'emulator-\d+', ui.p.serial)
    assert ui.shell('getprop', 'ro.kernel.qemu').strip() == b'1'
    assert ui.shell('getprop', 'ro.build.version.sdk').strip() == b'35'
    ui.adb('install', '-r', str(ui.p.apk))
    ui.shell('input', 'keyevent', 'KEYCODE_WAKEUP')
    ui.shell('wm', 'dismiss-keyguard')
    ui.restart()
    ui.tap('导入队列')
    ui.wait('共 0 项 · 等待手动交接')
    assert not jobs(), 'Only use an empty queue on a dedicated emulator.'
    with tempfile.TemporaryDirectory(prefix='pfs-m2-') as tmp:
        lab = Path(tmp).resolve()
        name = f'm2-{uuid.uuid4().hex[:8]}.txt'
        fixture = lab / name
        remote = f'/sdcard/Download/{name}'
        data = bytes(range(251)) * 2048 + b'PFS mobile sample'
        fixture.write_bytes(data)
        assert ui.shell('sh', '-c', f'test ! -e {remote} && echo free').strip() == b'free'
        created = set()
        exported = []
        try:
            ui.adb('push', str(fixture), remote)
            ui.shell('am', 'broadcast', '-a', 'android.intent.action.MEDIA_SCANNER_SCAN_FILE',
                     '-d', f'file://{remote}')
            select(name)
            item, = jobs()
            request = private('cat', f'{PRIVATE}/{item}/request.json')
            obj = json.loads(request)
            assert obj['name'] == name and obj['op_id'] == item
            created.add(item)
            assert set(obj) == {'op_id', 'source_id', 'sha256', 'size', 'name'}
            assert str(uuid.UUID(obj['source_id'])) == obj['source_id']
            assert obj['size'] == len(data) and obj['sha256'] == hashlib.sha256(data).hexdigest()
            assert ui.shell('sha256sum', remote).split()[0].decode() == obj['sha256']
            select(name)
            assert jobs() == {item}
            ui.shell('am', 'force-stop', ui.PKG)
            private('mkdir', f'{PRIVATE}/.freezing')
            private('touch', f'{PRIVATE}/.freezing/payload.bin')
            ui.open_app()
            ui.tap('导入队列')
            ui.wait('共 1 项 · 等待手动交接')
            assert jobs() == {item}
            assert private('cat', f'{PRIVATE}/{item}/request.json') == request
            print('PASS SAF read-only freeze, source digest, same-ID retry, staging recovery and cold restart')
            # Modify only this test's copy. Old bytes remain exportable under the old identity.
            fixture.write_bytes(b'changed on the device')
            # adb push can replace the file and give the provider a *new* document ID.
            ui.shell('sh', '-c', f"printf 'changed on the device' > {remote}")
            ui.shell('am', 'broadcast', '-a', 'android.intent.action.MEDIA_SCANNER_SCAN_FILE',
                     '-d', f'file://{remote}')
            select(name)
            other, = jobs() - {item}
            changed = json.loads(private('cat', f'{PRIVATE}/{other}/request.json'))
            assert changed['name'] == name and changed['op_id'] == other
            created.add(other)
            assert changed['sha256'] == hashlib.sha256(fixture.read_bytes()).hexdigest()
            same_uri = private('cat', f'{PRIVATE}/{item}/source.key') == private('cat', f'{PRIVATE}/{other}/source.key')
            assert (changed['source_id'] == obj['source_id']) == same_uri
            assert changed['sha256'] != obj['sha256']
            print('PASS changed source gets a fresh operation and retains the original frozen snapshot')
            def save_document(op):
                ui.tap(op, True)
                ui.wait('导出明文交接包？')
                ui.tap('确认导出')
                ui.wait('Show roots')
                ui.tap('Show roots')
                ui.tap('Downloads')
                output = f'/sdcard/Download/PFS-{op}.zip'
                assert ui.shell('sh', '-c', f'test ! -e {output} && echo free').strip() == b'free'
                ui.tap('SAVE')
                exported.append(output)
                return output

            public = save_document(item)
            ui.wait('已导出交接包 · 尚未提交')
            ui.wait(item, True)
            path = lab / 'handoff.zip'
            ui.adb('pull', public, str(path))
            replay(lab, path, data, request, ui.p.bins.resolve())
            assert ui.shell('sha256sum', remote).split()[0].decode() == hashlib.sha256(fixture.read_bytes()).hexdigest()
            # Same length, different contents. Export must not hand out altered bytes.
            bad = f'{PRIVATE}/{other}/payload.bin'
            private('sh', '-c', f"printf 'Changed on the device' > {bad}")
            assert int(private('stat', '-c', '%s', bad)) == changed['size']
            refused = save_document(other)
            ui.wait('私有副本校验失败', True)
            assert int(ui.shell('stat', '-c', '%s', refused)) == 0
            assert jobs() == created and private('cat', f'{PRIVATE}/{item}/request.json') == request
            print('PASS same-length damaged frozen content blocked before export, request evidence retained')
        finally:
            ui.shell('am', 'force-stop', ui.PKG)
            for op in created:
                for member in ('payload.bin', 'request.json', 'source.key'):
                    private('rm', '-f', f'{PRIVATE}/{op}/{member}')
                private('rmdir', f'{PRIVATE}/{op}')
            ui.shell('rm', '-f', remote)
            if exported:
                ui.shell('rm', '-f', *exported)


if __name__ == '__main__':
    main()
