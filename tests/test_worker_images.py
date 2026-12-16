"""What a worker opens: only the declared image format; and the connections it holds."""
import base64
import io
import os
import socket
import sys
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
if 'service' not in sys.modules:  # read once, by whichever test imports it first
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret'
try:
    from PIL import Image
    import service
except ImportError:
    service = None


def data_url(kind, raw):
    return f'data:image/{kind};base64,' + base64.b64encode(raw).decode()


def encoded(kind, mode='RGB', size=(64, 48)):
    out = io.BytesIO()
    Image.new(mode, size, 'white').save(out, kind)
    return out.getvalue()


@unittest.skipIf(service is None, 'needs Pillow')
class Images(unittest.TestCase):
    def test_the_three_formats_open(self):
        for kind in ('png', 'jpeg', 'webp'):
            self.assertEqual(service.decode_image(data_url(kind, encoded(kind.upper()))).size, (64, 48), kind)

    def test_a_file_of_another_format_is_refused_whatever_it_is_called(self):
        photo_cd = bytearray(b'\xff\xd8\xff\xe0' + b'\0' * 800_000)
        photo_cd[2048:2052] = b'PCD_'
        files = {'gif': encoded('GIF', 'P'), 'bmp': encoded('BMP'), 'tiff': encoded('TIFF'), 'ico': encoded('ICO'), 'photo cd in a jpeg': bytes(photo_cd), 'svg': b'<svg/>', 'empty': b''}
        for name, raw in files.items():
            for kind in ('png', 'jpeg', 'webp'):
                with self.subTest(f'{name} as {kind}'), self.assertRaises(ValueError):
                    service.decode_image(data_url(kind, raw))
        for kind, raw in (('png', encoded('JPEG')), ('jpeg', encoded('PNG')), ('webp', encoded('PNG'))):
            with self.assertRaises(ValueError):
                service.decode_image(data_url(kind, raw))

    def test_a_jpeg_whose_tags_all_name_one_big_value_opens_without_filling_memory_or_the_log(self):
        # CVE-2026-128066: 4000 entries of 300 kB each took 1.2 GB in Pillow 12.3.
        import json
        import struct
        import subprocess
        entries, value = 4000, 300_000
        table = 2 + entries * 12 + 4
        tiff = b'II*\0' + struct.pack('<IH', 8, entries)
        tiff += b''.join(struct.pack('<HHII', 40000 + i, 7, value, 8 + table) for i in range(entries)) + bytes(4) + b'A' * value
        base = encoded('JPEG')
        parts = [base[:2]]
        for at in range(0, len(tiff), 65000):
            payload = b'Exif\0\0' + tiff[at:at + 65000]
            parts.append(b'\xff\xe1' + struct.pack('>H', len(payload) + 2) + payload)
        raw = b''.join(parts) + base[2:]
        # In a new interpreter started as the app starts a worker: the unittest
        # runner resets the warning filters of this process, a worker's are its own.
        # What the worker writes to stderr is what reaches the app's log.
        child = (
            'import json, sys, tracemalloc\n'
            f'sys.path[:0] = {[str(Path(__file__).resolve().parents[1] / "reader"), *sys.path]!r}\n'
            'import service\n'
            'url = sys.stdin.read()\n'
            'tracemalloc.start()\n'
            'size = service.decode_image(url).size\n'
            'print(json.dumps({"size": list(size), "peak": tracemalloc.get_traced_memory()[1]}))\n'
        )
        env = {**os.environ, 'MANGA_LENS_WORKER_SECRET': 'test-secret'}
        run = subprocess.run([sys.executable, '-I', '-B', '-u', '-X', 'utf8', '-c', child], input=data_url('jpeg', raw),
                             capture_output=True, text=True, encoding='utf-8', env=env, timeout=120)
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        result = json.loads(run.stdout)
        self.assertEqual(result['size'], [64, 48])
        self.assertLess(result['peak'], 50_000_000)
        self.assertLess(len(run.stderr), 2000, run.stderr[:500])

    def test_other_addresses_are_refused(self):
        for value in (None, 7, '', 'http://example.com/a.png', 'data:image/gif;base64,AAAA', 'data:image/png,AAAA', 'data:image/png;base64', 'data:text/html;base64,AAAA'):
            with self.assertRaises(ValueError):
                service.decode_image(value)


@unittest.skipIf(service is None, 'needs Pillow')
class Connections(unittest.TestCase):
    def setUp(self):
        class Quick(service.Handler):
            timeout = 1
        class Small(service.WorkerServer):
            connections = 64
        self.server = Small(('127.0.0.1', 0), Quick)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.address = self.server.server_address

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def ask(self):
        with socket.create_connection(self.address, timeout=5) as client:
            client.sendall(b'GET /nothing HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n')
            return client.recv(100)

    def test_a_worker_waits_for_a_request_only_so_long(self):
        self.assertIsNotNone(service.Handler.timeout)
        self.assertLessEqual(service.Handler.timeout, 30)
        with socket.create_connection(self.address, timeout=10) as client:
            client.sendall(b'GET /health HTTP/1.1\r\nHost: 127')
            started = time.monotonic()
            self.assertEqual(client.recv(100), b'', 'closed')
            self.assertLess(time.monotonic() - started, 5)

    def test_a_request_sent_byte_by_byte_is_ended_too(self):
        with socket.create_connection(self.address, timeout=10) as client:
            started = time.monotonic()
            with self.assertRaises(OSError):
                for _ in range(40):
                    client.sendall(b'G')
                    time.sleep(0.2)
            self.assertLess(time.monotonic() - started, 5)

    def test_a_long_answer_is_not_ended(self):
        class Slow(service.Handler):
            timeout = 1
            def do_GET(self):
                time.sleep(2.5)
                self.send_json(200, {'slow': True})
        server = service.WorkerServer(('127.0.0.1', 0), Slow)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with socket.create_connection(server.server_address, timeout=10) as client:
                client.sendall(b'GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n')
                received = b''
                while part := client.recv(1000):
                    received += part
            self.assertIn(b'"slow": true', received)
        finally:
            server.shutdown()
            server.server_close()

    def test_hundreds_of_idle_connections_do_not_shut_the_app_out(self):
        self.assertGreaterEqual(service.WorkerServer.connections, 1024)
        server = service.WorkerServer(('127.0.0.1', 0), service.Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        held = [socket.create_connection(server.server_address, timeout=5) for _ in range(400)]
        try:
            with socket.create_connection(server.server_address, timeout=10) as client:
                client.sendall(b'GET /nothing HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n')
                self.assertIn(b'404', client.recv(100))
        finally:
            for client in held:
                client.close()
            server.shutdown()
            server.server_close()

    def test_idle_connections_are_bounded_and_given_back(self):
        self.server.RequestHandlerClass.timeout = 4
        held = [socket.create_connection(self.address, timeout=5) for _ in range(64 + 40)]
        try:
            most = 0
            for _ in range(20):
                most = max(most, sum('process_request_thread' in thread.name for thread in threading.enumerate()))
                time.sleep(0.05)
            self.assertEqual(most, 64)
            time.sleep(5)
            self.assertIn(b'404', self.ask(), 'the slots come back once idle connections time out')
        finally:
            for client in held:
                client.close()


if __name__ == '__main__':
    unittest.main()
