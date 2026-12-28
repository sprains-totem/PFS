"""Test independent local S3/WebDAV endpoints against temporary local data."""
from pathlib import Path
import tempfile
import subprocess
import json
import sys
import os
import time
import socket

tool = Path(__file__).resolve().parents[1] / 'target/release/pfs-storage'
rclone = Path(sys.argv[1]).resolve()


def check(plugin):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        files = root / 'files'
        (files / 'bucket/pfs/probe').mkdir(parents=True)
        binding = root / 'binding.json'
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        host = '127.0.0.1:' + str(port)
        auth = 'sample:local-only'
        config = {'instance':'test-'+plugin,'plugin':plugin,'prefix':'pfs',
                  'region':'us-east-1','root': 'http://'+host+'/bucket/'}
        if plugin == 'local':
            config['root'] = str(files/'bucket')
        binding.write_text(json.dumps(config))
        env = {'HOME':tmp, 'RCLONE_CONFIG':os.devnull}
        server = None
        if plugin != 'local':
            options = ['--auth-key','sample,local-only'] if plugin == 's3' else ['--user','sample','--pass','local-only']
            server = subprocess.Popen([rclone,'serve',plugin,files,'--addr',host,*options],
                                      env=env,stdout=subprocess.DEVNULL)
        try:
            if server:
                for _ in range(100):
                    if server.poll() is not None:
                        raise RuntimeError('test service exited')
                    with socket.socket() as sock:
                        if sock.connect_ex(('127.0.0.1', port)) == 0:
                            break
                    time.sleep(0.05)
            test = [tool, '--binding',binding]
            proc = subprocess.run([*test,'probe','--allow-test-writes'],env={**env,'PFS_STORAGE_AUTH':auth},capture_output=True)
            if proc.returncode:
                print(plugin,proc.stderr.decode())
                raise RuntimeError('probe failed')
            report=json.loads(proc.stdout)
            print(plugin, json.dumps({k:v for k,v in report.items() if k not in ('binding','residual','tested_at')}))
            assert report['discovery'] and report['readback'] and not report['delete']
            assert report['can_publish'] == report['conditional']
            listing = json.loads(subprocess.check_output([*test,'list','probe/','--limit','2'],
                                                        env={**env,'PFS_STORAGE_AUTH':auth}))
            expected = set(report['residual'])
            possible = set((report['multipart'] or {}).get('residual', []))
            assert expected <= set(listing) <= expected | possible
            if server:
                denied = subprocess.run([*test,'list','probe/'],env=env,capture_output=True)
                assert denied.returncode != 0
        finally:
            if server:
                server.terminate()
                server.wait(timeout=10)


for plugin in ['local','webdav','s3']:
    check(plugin)
