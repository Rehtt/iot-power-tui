"""Configuration drain/retry, API v2 write authentication and cancellation tests."""
import os
from pathlib import Path
import sqlite3
import tempfile
import urllib.error
from service_smoke import Service
import tui_smoke


def reject(call, expected):
    try:
        call()
        raise AssertionError('Request unexpectedly succeeded')
    except urllib.error.HTTPError as error:
        assert error.code == expected, (error.code, error.read())


def main():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        service = Service(root/'data')
        try:
            initial = service.request('/status')
            identity = initial['session_id']
            config = dict(buffer_size_bytes=10000000, sample_rate_hz=10000, revision=0)
            assert service.request('/config', config, 'PUT')['state'] == 'idle'
            database = service.database(identity)
            with sqlite3.connect(database) as connection:
                connection.execute("CREATE TRIGGER fail_write BEFORE INSERT ON chunks BEGIN SELECT RAISE(FAIL,'synthetic write failure'); END")
            config['sample_rate_hz'] = 1
            service.request('/config', config, 'PUT')
            service.wait(lambda: service.request('/config')['state'] == 'failed')
            assert service.request('/status')['session_id'] == identity
            assert service.request('/status')['buffered_bytes'] > 0
            with sqlite3.connect(database) as connection:
                connection.execute('DROP TRIGGER fail_write')
            service.request('/config', config, 'PUT')
            service.wait(lambda: service.request('/config')['revision'] == 1)
            service.wait(lambda: service.request('/status')['session_id'] not in (None, identity))
            reject(lambda: service.request('/config', config, 'PUT'), 409)
            code, output = tui_smoke.run_tui(['--client', '--addr', service.addr], [(.4, b'c'), (.8, b'\x1b'), (1., b'c'), (1.4, b'10M\t333\r'), (2.4, b'q')])
            assert code == 0, output[-3000:]
            assert service.request('/config')['sample_rate_hz'] == 333
            current = service.request('/status')['session_id']
            code, output = tui_smoke.run_tui(['--client', '--addr', service.addr], [(.4, b's'), (.8, b'\x1b'), (1.2, b'q')])
            assert code == 0 and service.request('/status')['session_id'] == current, output[-3000:]
            print('PASS idempotency, stale revision, failed drain retry, configuration editor and Esc cancellation')
        finally:
            service.stop()
        clean = os.environ.copy()
        clean.pop('IOT_POWER_TOKEN', None)
        readonly = Service(root/'readonly', listen='0.0.0.0', env=clean)
        try:
            config = dict(buffer_size_bytes=10000000, sample_rate_hz=333, revision=0)
            reject(lambda: readonly.request('/config', config, 'PUT'), 401)
            assert readonly.request('/status')['accepted'] > 0
        finally:
            readonly.stop()
        authenticated = Service(root/'authenticated', listen='0.0.0.0', env={**clean, 'IOT_POWER_TOKEN': 'synthetic-token'})
        try:
            reject(lambda: authenticated.request('/config', config, 'PUT', token='wrong'), 401)
            assert authenticated.request('/config', config, 'PUT', token='synthetic-token')['state'] == 'applying'
            authenticated.wait(lambda: authenticated.request('/config')['revision'] == 1)
        finally:
            authenticated.stop()
        print('PASS non-loopback writes require configured Bearer token, reads remain available')


if __name__ == '__main__':
    main()
