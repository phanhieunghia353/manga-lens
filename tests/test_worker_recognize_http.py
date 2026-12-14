"""Loopback HTTP integration test for `POST /recognize` and `GET /health`."""
import base64
import io
import json
import os
import sys
import threading
import unittest
import urllib.error
import urllib.request
from pathlib import Path

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
if 'service' not in sys.modules:
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret-for-worker-recognize-http'
import service  # noqa: E402


def tiny_png_data_url():
    buf = io.BytesIO()
    Image.new('RGB', (16, 16), (255, 255, 255)).save(buf, format='PNG')
    return 'data:image/png;base64,' + base64.b64encode(buf.getvalue()).decode('ascii')


class FakeOcr:
    def read_many_with_info(self, jobs):
        results = [{'text': 'こんにちは'} for _ in jobs]
        info = {
            'model': 'fake-ocr',
            'name': 'Fake OCR',
            'revision': 'rev1',
            'pipelineFingerprint': 'fp',
            'requestedDevice': 'auto',
            'execution': {'backend': 'onnx', 'device': 'cpu'},
            'fallbackReason': None,
        }
        return results, info

    def health(self):
        return {
            'model': 'fake-ocr',
            'name': 'Fake OCR',
            'revision': 'rev1',
            'pipelineFingerprint': 'fp',
            'requestedDevice': 'gpu',
            'execution': {'backend': 'onnx', 'device': 'gpu'},
            'fallbackReason': None,
        }


class WorkerRecognizeHttpTests(unittest.TestCase):
    TEST_SECRET = b'test-secret-for-worker-recognize-http'

    def setUp(self):
        self._orig_secret = service.WORKER_SECRET
        service.WORKER_SECRET = self.TEST_SECRET

        reader = object.__new__(service.Reader)
        reader.component = 'ocr'
        reader.device = 'cpu'
        reader.lock = threading.Lock()
        reader.models = {'ocr': {'repo': 'fake/ocr', 'revision': 'rev1'}}
        reader.detector = None
        reader.processor = None
        reader.torch = None
        reader.ocr = FakeOcr()

        class TestHandler(service.Handler):
            pass

        TestHandler.reader = reader
        self.server = service.WorkerServer(('127.0.0.1', 0), TestHandler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.port = self.server.server_address[1]
        self.png_url = tiny_png_data_url()

    def tearDown(self):
        self.server.shutdown()
        self.thread.join(timeout=5)
        self.server.server_close()
        service.WORKER_SECRET = self._orig_secret

    def _request(self, method, path, body=None, headers=None):
        url = f'http://127.0.0.1:{self.port}{path}'
        req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, json.loads(resp.read().decode('utf-8'))
        except urllib.error.HTTPError as err:
            return err.code, json.loads(err.read().decode('utf-8'))

    def test_recognize_valid_request_returns_200_and_cpu_execution(self):
        payload = json.dumps({
            'contractVersion': '1',
            'sourceLanguage': 'ja',
            'image': self.png_url,
            'regions': [{'id': 'r1', 'box': [100, 100, 500, 500]}],
        }).encode('utf-8')
        status, body = self._request(
            'POST',
            '/recognize',
            body=payload,
            headers={
                'Content-Type': 'application/json',
                'X-Manga-Worker-Secret': self.TEST_SECRET.decode('ascii'),
            },
        )
        self.assertEqual(status, 200)
        self.assertEqual(body['execution']['device'], 'cpu')
        self.assertEqual(body['ocr']['execution']['device'], 'cpu')
        self.assertIsInstance(body['elapsedMs'], int)
        self.assertEqual(len(body['regions']), 1)
        self.assertEqual(body['regions'][0]['original'], 'こんにちは')

    def test_recognize_without_secret_returns_403(self):
        payload = json.dumps({
            'contractVersion': '1',
            'sourceLanguage': 'ja',
            'image': self.png_url,
            'regions': [{'id': 'r1', 'box': [100, 100, 500, 500]}],
        }).encode('utf-8')
        status, _ = self._request(
            'POST',
            '/recognize',
            body=payload,
            headers={'Content-Type': 'application/json'},
        )
        self.assertEqual(status, 403)

    def test_recognize_wrong_content_type_returns_415(self):
        status, _ = self._request(
            'POST',
            '/recognize',
            body=b'{}',
            headers={
                'Content-Type': 'text/plain',
                'X-Manga-Worker-Secret': self.TEST_SECRET.decode('ascii'),
            },
        )
        self.assertEqual(status, 415)

    def test_recognize_invalid_region_returns_400(self):
        payload = json.dumps({
            'contractVersion': '1',
            'sourceLanguage': 'ja',
            'image': self.png_url,
            'regions': [{'id': 123, 'box': [100, 100, 500, 500]}],
        }).encode('utf-8')
        status, _ = self._request(
            'POST',
            '/recognize',
            body=payload,
            headers={
                'Content-Type': 'application/json',
                'X-Manga-Worker-Secret': self.TEST_SECRET.decode('ascii'),
            },
        )
        self.assertEqual(status, 400)

    def test_health_reports_gpu_execution(self):
        status, body = self._request('GET', '/health')
        self.assertEqual(status, 200)
        self.assertEqual(body['execution']['device'], 'gpu')


if __name__ == '__main__':
    unittest.main()
