"""End-to-end process smoke test. Uses only temporary synthetic files."""
from pathlib import Path
import tempfile
import subprocess
import json
import os

BIN = Path(__file__).resolve().parents[1] / 'target/release'


def run(*args, status=0, request=None):
    proc = subprocess.run([str(arg) for arg in args], capture_output=True,
                          input=json.dumps(request).encode() if request else None)
    assert proc.returncode == status, (proc.returncode, proc.stderr)
    return json.loads(proc.stdout or proc.stderr)


with tempfile.TemporaryDirectory() as d:
    base = Path(d).resolve()
    src, db, vault, key, recovered = [base / n for n in
        ('来源', 'index', 'vault', 'recovery.pfskey', 'recovered')]
    for p in (src, vault, recovered):
        p.mkdir()
    (src/'目录').mkdir()
    file = src/'目录/杭州.txt'
    data = b'PFS-synthetic' * 11000
    file.write_bytes(data)
    os.link(file, src/'alias.txt')
    (src/'copy.txt').write_bytes(data)
    (src/'empty').touch()
    pfs = (BIN/'pfs', '--home', db)
    root = run(*pfs, 'add', src)['root']
    assert run(BIN/'pfs-worker', '--home', db)['scan']['reads'] == 0
    page = run(*pfs, 'request', request={'action':'list','filter':{'text':'杭州'}})
    assert page['summary']['total'] == 1
    asset = page['page']['items'][0]['id']
    assert len(run(*pfs,'details',asset)['paths']) == 2
    preview = run(*pfs,'preview',json.dumps({'op':'edit','asset':asset,'place':'杭州'}))
    run(*pfs,'commit',preview['plan'])
    run(*pfs, 'vault-init', vault, key)
    assert key.stat().st_mode & 0o077 == 0
    point = run(*pfs, 'capture', root, vault, key)['point']
    # Move the only working tree and catalog out of the expected paths.
    src.rename(base/'detached')
    db.rename(base/'detached-db')
    restore = (BIN/'pfs-restore','--vault',vault,'--key',key)
    assert run(*restore,'list')[0]['id'] == point
    assert run(*restore,'verify',point)['verified']
    report = run(*restore,'export',point,recovered)
    assert report['copies'] == 3 and report['links'] == 1
    assert (recovered/'files/目录/杭州.txt').read_bytes() == data
    assert (recovered/'files/alias.txt').samefile(recovered/'files/目录/杭州.txt')
    assert not (recovered/'files/copy.txt').samefile(recovered/'files/alias.txt')
    assert '杭州' in (recovered/'pfs-catalog.json').read_text()
    run(*restore,'export',point,recovered,status=1)
    obj = next((vault/'objects').glob('*.bin'))
    obj.rename(base/'unavailable')
    failed = run(*restore,'verify',point,status=2)
    assert not failed['verified'] and len(failed['errors']) == 1
    print('PASS independent restore, SHA-256, entry groups, missing-object exit status, request bridge')
