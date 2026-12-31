"""Independent binaries, compatibility and live single-space contention."""
import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import tempfile
import time
import uuid
import hashlib

REPO = Path(__file__).resolve().parents[1]
ARGS = argparse.ArgumentParser()
ARGS.add_argument('--bins', default=REPO / 'target/release', type=Path)
ARGS.add_argument('--desktop-smoke', type=Path)
args = ARGS.parse_args()
cli, worker, restore, storage = (args.bins.resolve() / p for p in
    ('pfs', 'pfs-worker', 'pfs-restore', 'pfs-storage'))


def run(*cmd, body=None, exit_code=0):
    process = subprocess.run([str(a) for a in cmd], input=body, capture_output=True, timeout=15)
    assert process.returncode == exit_code, (cmd, process.stderr, process.stdout)
    return json.loads(process.stderr if exit_code else process.stdout)


def call(cmd, body, exit_code=0):
    return run(*cmd, 'request', body=json.dumps(body).encode(), exit_code=exit_code)


@contextlib.contextmanager
def holder(binary_cmd, catalog):
    # Only the designated child can own owner.lock. Use a SQLite reservation
    # to keep it inside Catalog::open, then stop it after observing the lock.
    with contextlib.closing(sqlite3.connect(catalog / 'index.sqlite')) as db:
        db.execute('BEGIN IMMEDIATE')
        p = subprocess.Popen([str(a) for a in binary_cmd], stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 3
            with (catalog / 'owner.lock').open('rb') as lock:
                while True:
                    assert p.poll() is None and time.monotonic() < deadline, 'Owner did not acquire lock'
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        p.send_signal(signal.SIGSTOP)
                        _, status = os.waitpid(p.pid, os.WUNTRACED)
                        assert os.WIFSTOPPED(status)
                        break
                    fcntl.flock(lock, fcntl.LOCK_UN)
                    time.sleep(.005)
            db.rollback()
            yield
        finally:
            db.rollback()
            if p.poll() is None:
                p.send_signal(signal.SIGCONT)
            out, err = p.communicate(timeout=15)
            assert p.returncode == 0, (out, err)


for tool, catalog, vault in [(cli, True, True), (worker, True, False),
                             (restore, False, True), (storage, False, True)]:
    desc = run(tool, 'describe')
    assert desc['host'] == tool.name and desc['sdk_api'] == 1
    assert ('catalog' in desc) == catalog and ('vault_format' in desc) == vault
    assert desc['delete'] is False and desc['authoritative_publish'] is False

with tempfile.TemporaryDirectory() as d:
    base = Path(d).resolve()
    index = base / 'index'
    c = (cli, '--home', index)
    w = (worker, '--home', index)
    unsupported = {'action': 'commit', 'plan': 'invalid', 'command_schema': 400}
    assert call(c, unsupported, 1)['code'] == 'UNSUPPORTED_COMMAND_SCHEMA'
    assert call(c, {'action':'list', 'sdk_api': None}, 1)['code'] == 'UNSUPPORTED_SDK_API'
    assert run(*c, 'request', body=b'{}' + b' ' * 1_048_576, exit_code=1)['code'] == 'REQUEST_TOO_LARGE'
    assert not index.exists()

    index.mkdir()
    db_path = index / 'index.sqlite'
    with contextlib.closing(sqlite3.connect(db_path)) as db:
        with db:
            db.executescript((REPO / 'core/src/schema.sql').read_text())
            db.execute("INSERT INTO jobs(kind,state) VALUES('scan','running')")
    assert call(c, unsupported, 1)['code'] == 'UNSUPPORTED_COMMAND_SCHEMA'
    with contextlib.closing(sqlite3.connect(db_path)) as db:
        assert db.execute('PRAGMA user_version').fetchone()[0] == 1
        assert db.execute('SELECT state FROM jobs').fetchone()[0] == 'running'
    run(*w)
    with contextlib.closing(sqlite3.connect(db_path)) as db:
        assert db.execute('PRAGMA user_version').fetchone()[0] == 2
        assert db.execute('SELECT state FROM jobs ORDER BY id').fetchall() == [('paused',), ('done',)]

    src = base / 'source'
    src.mkdir()
    (src / '武汉.jpg').write_bytes(b'PFS integration data')
    root = run(*c, 'add', src)['root']
    request = {'action':'list', 'sdk_api':1, 'command_schema':1, 'filter':{'text':'武汉'}}
    items = call(c, request)['page']['items']
    assert items == run(*c, 'query', json.dumps(request['filter']))['items']
    asset = items[0]['id']
    plan = call(c, {'action':'preview','intent':{'op':'edit','asset':asset,'place':'武汉'}})['plan']
    receipt = run(*c, 'commit', plan)
    assert call(c, {'action':'commit','plan':plan}) == receipt

    busy = {'error':'SPACE_BUSY','code':'SPACE_BUSY','retryable':True}
    with holder(w, index):
        assert call(c, request, 1) == busy
        if args.desktop_smoke:
            subprocess.run([str(args.desktop_smoke), str(index), '--busy-only'], check=True, timeout=15)
    assert call(c, request)['page']['items'][0]['place'] == '武汉'
    engine = args.desktop_smoke.with_name('pfs-engine') if args.desktop_smoke else cli
    with holder((engine, '--home', index, 'scan'), index):
        assert run(*w, exit_code=1) == busy
    assert run(*w)['scan']['reads'] == 0

    vault, key = base / 'vault', base / 'key.pfskey'
    vault.mkdir()
    run(*c, 'vault-init', vault, key)
    point = run(*c, 'capture', root, vault, key)['point']
    recovery = (restore, '--vault', vault, '--key', key)
    assert run(*recovery, 'inspect', point)['entries'][0]['asset'] == asset
    assert run(*recovery, 'verify', point)['verified']
    imported_path = base / 'managed-import.bin'
    imported_path.write_bytes(b'one managed file')
    spec = {'op_id': str(uuid.uuid4()), 'source_id': str(uuid.uuid4()),
            'name': '采集.bin', 'sha256': hashlib.sha256(imported_path.read_bytes()).hexdigest(),
            'size': imported_path.stat().st_size}
    imported = run(*c, 'import', vault, key, '--source', imported_path,
                   body=json.dumps(spec, ensure_ascii=False).encode())
    assert imported['status'] == 'committed_local'
    imported_path.unlink()
    assert run(*c, 'import', vault, key, body=json.dumps(spec).encode()) == imported
    assert run(*recovery, 'verify', imported['point'])['verified']
    header = vault / 'vault.meta.json'
    contents = json.loads(header.read_bytes())
    header.write_text(json.dumps(dict(contents, format=400)))
    a = run(*recovery, 'list', exit_code=1)
    b = run(*c, 'capture', root, vault, key, exit_code=1)
    assert a == b and a['code'] == 'UNSUPPORTED_FORMAT'

    with contextlib.closing(sqlite3.connect(db_path)) as db:
        db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
        db.execute('PRAGMA journal_mode=DELETE')
        db.execute('PRAGMA user_version=400')
    previous = db_path.read_bytes()
    assert run(*w, exit_code=1) == call(c, request, 1)
    assert call(c, request, 1)['code'] == 'UNSUPPORTED_CATALOG'
    assert db_path.read_bytes() == previous

print('PASS independent host descriptions, old catalog migration, shared queries/commands/vault errors, both lock directions')
