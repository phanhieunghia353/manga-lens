"""The worker HTTP gate: loopback Host, no browser Origin, and the per-launch secret."""
import os
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
if 'service' not in sys.modules:  # read once, by whichever test imports it first
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret'
import service  # noqa: E402  (reads the secret at import, like a real worker)


class Request(service.Handler):
    """The real handler class with only its request headers set (no socket)."""
    def __init__(self, headers):
        self.headers = headers


def request(**headers):
    return Request(headers)


class WorkerSecretTests(unittest.TestCase):
    def test_secret_is_read_once_and_removed_from_the_environment(self):
        self.assertEqual(service.WORKER_SECRET, b'test-secret')
        self.assertNotIn('MANGA_LENS_WORKER_SECRET', os.environ)

    def test_requests_need_the_secret(self):
        allowed = service.Handler.allowed
        self.assertTrue(allowed(request(**{'Host': '127.0.0.1:18873', 'X-Manga-Worker-Secret': 'test-secret'})))
        self.assertFalse(allowed(request(Host='127.0.0.1:18873')))
        self.assertFalse(allowed(request(**{'Host': '127.0.0.1:18873', 'X-Manga-Worker-Secret': 'test-secreT'})))
        self.assertFalse(allowed(request(**{'Host': '127.0.0.1:18873', 'X-Manga-Worker-Secret': 'tést'})))

    def test_browser_and_foreign_hosts_stay_refused_even_with_the_secret(self):
        allowed = service.Handler.allowed
        self.assertFalse(allowed(request(**{'Host': 'evil.example', 'X-Manga-Worker-Secret': 'test-secret'})))
        self.assertFalse(allowed(request(**{'Host': '127.0.0.1:18873', 'Origin': 'https://evil.example', 'X-Manga-Worker-Secret': 'test-secret'})))

    def test_health_proves_the_secret_without_needing_it(self):
        import hashlib, hmac
        nonce = 'a' * 64
        handler = request(**{'Host': '127.0.0.1:18873', 'X-Manga-Worker-Nonce': nonce})
        self.assertTrue(service.Handler.local(handler), 'health needs no secret')
        expected = hmac.new(b'test-secret', nonce.encode(), hashlib.sha256).hexdigest()
        self.assertEqual(service.Handler.proof(handler), {'X-Manga-Worker-Proof': expected})
        self.assertEqual(service.Handler.proof(request(**{'X-Manga-Worker-Nonce': 'short'})), {})
        self.assertEqual(service.Handler.proof(request(**{'X-Manga-Worker-Nonce': 'é' * 20})), {})
        self.assertFalse(service.Handler.local(request(Host='127.0.0.1:18873', Origin='https://evil.example')))

    def test_the_port_cannot_be_shared(self):
        import socket
        server = service.WorkerServer(('127.0.0.1', 0), service.Handler)
        try:
            thief = socket.socket()
            thief.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            with self.assertRaises(OSError):
                thief.bind(server.server_address)
            thief.close()
        finally:
            server.server_close()

    def test_without_a_secret_nothing_is_served_and_the_worker_does_not_start(self):
        original = service.WORKER_SECRET
        try:
            service.WORKER_SECRET = b''
            self.assertFalse(service.Handler.allowed(request(Host='localhost:18873')))
            self.assertFalse(service.Handler.allowed(request(**{'Host': 'localhost:18873', 'X-Manga-Worker-Secret': ''})))
            self.assertEqual(service.Handler.proof(request(**{'X-Manga-Worker-Nonce': 'a' * 64})), {})
            with self.assertRaises(SystemExit):
                service.require_secret()
            service.WORKER_SECRET = b'f' * 64
            service.require_secret()
        finally:
            service.WORKER_SECRET = original


if __name__ == '__main__':
    unittest.main()
