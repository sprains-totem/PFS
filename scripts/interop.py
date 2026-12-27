"""Independent rclone crypt vectors. No existing rclone config or user files."""
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

BIN = Path(__file__).resolve().parents[1] / 'target/release'
rclone = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as work:
    work = Path(work).resolve()
    src = work / 'input'
    vault = work / 'vault'
    key = work / 'test.pfskey'
    src.mkdir()
    vault.mkdir()
    for n in (0, 1, 65535, 65536, 65537, 198765):
        (src / str(n)).write_bytes(bytes(i % 251 for i in range(n)))
    cmd = [BIN/'pfs', '--home', work/'catalog']
    root = json.loads(subprocess.check_output([*cmd,'add',src]))['root']
    subprocess.check_call([*cmd,'vault-init',vault,key], stdout=subprocess.DEVNULL)
    point = json.loads(subprocess.check_output([*cmd,'capture',root,vault,key]))['point']
    manifest = json.loads(subprocess.check_output([BIN/'pfs-restore','--vault',vault,
                                                  '--key',key,'inspect',point]))
    env = {'HOME':str(work),'RCLONE_CONFIG':os.devnull, 'RCLONE_CONFIG_VECTOR_TYPE':'crypt',
           'RCLONE_CONFIG_VECTOR_REMOTE':str(vault / 'objects'),
           'RCLONE_CONFIG_VECTOR_FILENAME_ENCRYPTION':'off'}
    for which, line in zip(('PASSWORD','PASSWORD2'),key.read_bytes().splitlines()):
        env['RCLONE_CONFIG_VECTOR_'+which] = subprocess.check_output(
            [rclone,'obscure','-'],env=env,input=line+b'\n').strip().decode()
    for obj in manifest['objects'].values():
        raw = subprocess.check_output([rclone, 'cat', 'vector:'+obj['generation']],env=env)
        original = src / str(obj['size'])
        assert raw == original.read_bytes()
        subprocess.check_call([rclone,'copyto',original,'vector:fixture-'+str(obj['size'])],env=env)
    # The Rust integration test consumes only these temporary, generated vectors.
    subprocess.run(['cargo','test','--release','--locked','-p','pfs-core',
                    '--test','interop','--','--ignored'],check=True,
                   env={**os.environ,'PFS_VECTOR_DIR':str(work)})
    print('PASS PFS <-> rclone, 6 lengths including empty and block boundaries')
