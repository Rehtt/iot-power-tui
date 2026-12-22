"""Standalone downloads, export exclusion and stalled remote request cancellation."""
import http.client
import http.server
import json
from pathlib import Path
import shutil
import sqlite3
import tempfile
import threading
import time
import urllib.error
from service_smoke import Service
import tui_smoke


def main():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        service = Service(root/'data')
        try:
            initial = service.request('/status')
            identity = initial['session_id']
            service.request(f'/sessions/{identity}/rotate', {'action': 'save'}, 'POST')
            # Generate a large synthetic payload in a table that download must preserve.
            database = service.database(identity)
            with sqlite3.connect(database) as connection:
                connection.execute('CREATE TABLE synthetic_payload(value BLOB)')
                connection.executemany('INSERT INTO synthetic_payload VALUES(zeroblob(65536))', [()]*1024)
            held = http.client.HTTPConnection(service.addr, timeout=20)
            held.request('GET', f'/api/v2/sessions/{identity}/download')
            response = held.getresponse()
            assert response.status == 200
            try:
                service.opener.open(service.base+f'/sessions/{identity}/download', timeout=3)
                raise AssertionError('Concurrent download was accepted')
            except urllib.error.HTTPError as error:
                assert error.code == 409
            before = service.request('/status')['accepted']
            latencies = []
            for _ in range(5):
                at = time.monotonic()
                status = service.request('/status')
                latencies.append(time.monotonic()-at)
                time.sleep(.1)
            assert status['accepted'] > before and max(latencies) < 2
            response.close()
            held.close()
            deadline = time.monotonic()+10
            while True:
                try:
                    with service.opener.open(service.base+f'/sessions/{identity}/download', timeout=20) as response:
                        with (root/'complete.db').open('wb') as target:
                            shutil.copyfileobj(response, target, 65536)
                    break
                except urllib.error.HTTPError as error:
                    assert error.code == 409 and time.monotonic() < deadline
                    time.sleep(.05)
            with sqlite3.connect(root/'complete.db') as connection:
                assert connection.execute('SELECT count(*) FROM synthetic_payload').fetchone()[0] == 1024
                assert connection.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
            snapshot = service.request('/status')
            print('PASS standalone completed download, exclusion, disconnect release and responsive status')
        finally:
            service.stop()

        operations = []

        class SlowPeer(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path.endswith('/status'):
                    body = json.dumps(snapshot).encode()
                    self.send_response(200)
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path.endswith('/sessions'):
                    body = json.dumps([dict(id=snapshot['session_id'], device='synthetic', started_at='2026-01-01T00:00:00Z', ended_at=None, saved=1, outcome=None, name='synthetic')]).encode()
                    self.send_response(200)
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                operations.append('GET')
                self.send_response(200)
                self.send_header('Content-Length', '100000000')
                self.end_headers()
                try:
                    self.wfile.write(b'SQLite format 3\x00')
                    self.wfile.flush()
                    time.sleep(6)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def do_POST(self):
                operations.append(self.command)
                time.sleep(6)
                try:
                    self.send_response(200)
                    self.end_headers()
                except (BrokenPipeError, ConnectionResetError):
                    pass

            do_DELETE = do_POST

        peer = http.server.ThreadingHTTPServer(('127.0.0.1', 0), SlowPeer)
        peer.daemon_threads = True
        thread = threading.Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            downloads = root/'interrupted'
            address = f'127.0.0.1:{peer.server_port}'
            for method, keys in [('GET', [(.4, b'd'), (.8, b'\x03')]), ('POST', [(.4, b's'), (.6, b'synthetic\r'), (.9, b'\x03')]), ('DELETE', [(.3, b'h'), (.6, b'\x1b[3~'), (.8, b'\t\r'), (1.1, b'\x03')])]:
                started = time.monotonic()
                code, output = tui_smoke.run_tui(['--client', '--addr', address, '--download-dir', str(downloads)], keys, timeout=4)
                assert code == 0 and time.monotonic()-started < 3, output[-3000:]
                assert not list(downloads.glob('*'))
                assert method in operations, (method, operations)
            print('PASS stalled download, rotate and delete can be cancelled promptly without partial files')
        finally:
            peer.shutdown()
            peer.server_close()


if __name__ == '__main__':
    main()
