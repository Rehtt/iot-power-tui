"""API v2 and remote TUI regression using synthetic data only."""
import concurrent.futures
import json
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid
import tui_smoke

BINARY = tui_smoke.BINARY


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


class Service:
    def __init__(self, root, source=None, listen='127.0.0.1', env=None):
        self.root = Path(root)
        self.addr = f'127.0.0.1:{free_port()}'
        self.base = f'http://{self.addr}/api/v2'
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        self.process = subprocess.Popen([str(BINARY), '--service', *(source or ['--mock']), '--addr', f'{listen}:{self.addr.rsplit(":", 1)[1]}', '--data-dir', str(root)], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=env)
        self.wait(lambda: (lambda status: status['accepted'] > 0 and status['session_id'])(self.request('/status')))

    def request(self, path, data=None, method=None, token=None):
        headers = {'Content-Type': 'application/json'}
        if token:
            headers['Authorization'] = f'Bearer {token}'
        request = urllib.request.Request(self.base+path, data=None if data is None else json.dumps(data).encode(), headers=headers, method=method)
        with self.opener.open(request, timeout=15) as response:
            body = response.read()
            return json.loads(body) if body else None

    def wait(self, predicate, timeout=10):
        deadline = time.monotonic()+timeout
        while time.monotonic() < deadline:
            try:
                result = predicate()
                if result:
                    return result
            except OSError:
                pass
            time.sleep(.05)
        raise AssertionError('Timed out waiting for service')

    def database(self, identity):
        return next(self.root.glob(f'sessions/*/{identity}.db'))

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        try:
            _, stderr = self.process.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            self.process.kill()
            _, stderr = self.process.communicate()
            raise AssertionError(f'Service failed to stop: {stderr.decode(errors="replace")}')
        if stderr and b"API:" in stderr:
            print(stderr.decode(errors="replace"))
        assert self.process.returncode == 0, stderr


def main():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        service = Service(root/'data')
        try:
            initial = service.request('/status')
            assert initial['version'] == 2
            assert uuid.UUID(initial['session_id']).version == 7
            with concurrent.futures.ThreadPoolExecutor(3) as pool:
                results = list(pool.map(lambda _: service.request('/status'), range(3)))
            assert all(item['instance'] == initial['instance'] for item in results)
            code, output = tui_smoke.run_tui(['--client', '--addr', service.addr, '--download-dir', str(root/'downloads')], [(.4, b'h'), (.8, b'd'), (1.3, b'd'), (1.8, b'\x1b'), (2.1, b'q')])
            assert code == 0, output[-3000:]
            files = list((root/'downloads').glob('*.db'))
            assert len(files) == 2, files
            assert all(uuid.UUID(file.stem).version == 7 for file in files)
            assert uuid.UUID(files[0].stem).version == 7
            with sqlite3.connect(files[0]) as connection:
                assert connection.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
                assert connection.execute('PRAGMA user_version').fetchone()[0] == 3
                assert connection.execute('SELECT partial FROM export_metadata').fetchone()[0] == 1
                accepted, saved = connection.execute('SELECT accepted_count,saved_source_count FROM sessions').fetchone()
                assert accepted == saved and accepted > 0
            current = service.request('/status')
            service.request(f"/sessions/{current['session_id']}/rotate", {'action': 'save', 'name': 'synthetic saved'}, 'POST')
            service.wait(lambda: service.request('/status')['session_id'] not in (None, current['session_id']))
            previous = current['session_id']
            rows = service.request(f'/sessions/{previous}/measurements')
            assert rows and rows[0]['voltage_v'] is not None
            history = service.request(f'/sessions/{previous}/history')
            assert history['session_id'] == previous and history['data']['points']
            code, output = tui_smoke.run_tui(['--client', '--addr', service.addr], [(.4, b'h'), (.7, b'v'), (1., b'\x1b'), (1.3, b'\x1b[B'), (1.5, b'\r'), (1.9, b'\x1b'), (2.2, b'\x1b'), (2.5, b'q')])
            assert code == 0, output[-3000:]
            service.request(f'/sessions/{previous}', method='DELETE')
            assert not list((root/'data').glob(f'sessions/*/{previous}.db'))
            print('PASS API v2 UUIDs, history download, barrier backup, views, rotate and file deletion')
        finally:
            service.stop()
        for database in (root/'data').glob('sessions/*/*.db'):
            with sqlite3.connect(database) as connection:
                accepted, saved, end = connection.execute('SELECT accepted_count,saved_source_count,ended_at FROM sessions').fetchone()
                assert accepted == saved and end
            assert not Path(str(database)+'-wal').exists() or Path(str(database)+'-wal').stat().st_size == 0
        print('PASS shutdown seals standalone session files')
        restarted = Service(root/'data')
        try:
            assert restarted.request('/status')['instance'] != initial['instance']
            assert len(restarted.request('/sessions')) >= 2
            code, output = tui_smoke.run_tui(['--client', '--addr', restarted.addr], [(.4, b'\x03')])
            assert code == 0, output[-3000:]
        finally:
            restarted.stop()
        print('PASS restart preserves historical files and client exit remains independent')
        with socket.socket() as occupied:
            occupied.bind(('127.0.0.1', 0))
            occupied.listen()
            target = root/'must-not-exist'
            result = subprocess.run([str(BINARY), '--service', '--mock', '--addr', f'127.0.0.1:{occupied.getsockname()[1]}', '--data-dir', str(target)], capture_output=True, timeout=5)
            assert result.returncode != 0 and not target.exists()
        print('PASS failed bind leaves capture unstarted')


if __name__ == '__main__':
    main()
