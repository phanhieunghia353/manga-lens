"""Loopback HTTP integration test for `POST /recognize` and `GET /health`."""
import base64
import http.client
import io
import json
import os
import sys
import threading
import unittest
from unittest import mock
import urllib.error
import urllib.request
from pathlib import Path

from PIL import Image

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
if 'service' not in sys.modules:
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret-for-worker-recognize-http'
import ctd_service  # noqa: E402
import ocr_backend  # noqa: E402
import ocr_device_selection  # noqa: E402
import service  # noqa: E402
from seeing_fakes import black_square, see  # noqa: E402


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

    def test_recognize_and_detect_return_gpu_failed_for_gpu_lost_and_hide_other_runtime_errors(self):
        """/recognize (service.Handler) and /detect (ctd_service.CTDHandler) return 500 {'error': 'gpu-failed'}
        for GpuLost('gpu-failed'), and keep today's general sentence without leaking other RuntimeError text."""
        self.assertTrue(
            hasattr(ocr_device_selection, 'GpuLost'),
            'GpuLost must be defined in ocr_device_selection',
        )
        GpuLost = ocr_device_selection.GpuLost

        def png_data_url(image):
            buf = io.BytesIO()
            image.save(buf, format='PNG')
            return 'data:image/png;base64,' + base64.b64encode(buf.getvalue()).decode('ascii')

        def post_json(port, path, secret_text, body):
            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
            try:
                conn.request(
                    'POST',
                    path,
                    body=body,
                    headers={
                        'Content-Type': 'application/json',
                        'Content-Length': str(len(body)),
                        service.SECRET_HEADER: secret_text,
                    },
                )
                resp = conn.getresponse()
                return resp.status, json.loads(resp.read().decode('utf-8'))
            finally:
                conn.close()

        gpu_lost_img = black_square((64, 64))
        boom_img = ocr_backend.test_picture()
        ok_img = Image.new('RGB', (64, 64), 'white')
        ok_img.paste('black', (0, 0, 20, 5))
        ok_img.paste('black', (40, 30, 64, 64))
        secret_text = 's' * 32

        # 1) /recognize through the real service.Handler
        class _SeeingOcr:
            def __init__(self):
                self.seen = []

            def read_many_with_info(self, jobs):
                shown = [see(crop) for crop in jobs]
                self.seen.append(shown)
                if 'あ' in shown:
                    raise GpuLost('gpu-failed')
                if '王' in shown:
                    raise RuntimeError('internal-ocr-secret-boom')
                return [{'text': text} for text in shown], {
                    'model': 'fake-ocr',
                    'name': 'Fake OCR',
                    'revision': 'rev1',
                    'pipelineFingerprint': 'fp',
                    'requestedDevice': 'gpu',
                    'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False},
                    'fallbackReason': None,
                }

        seeing_ocr = _SeeingOcr()
        reader = object.__new__(service.Reader)
        reader.component = 'ocr'
        reader.device = 'gpu'
        reader.lock = threading.Lock()
        reader.models = {'ocr': {'repo': 'fake/ocr', 'revision': 'rev1'}}
        reader.detector = None
        reader.processor = None
        reader.torch = None
        reader.ocr = seeing_ocr

        def recognize_body(img):
            return json.dumps({
                'contractVersion': '1',
                'sourceLanguage': 'ja',
                'image': png_data_url(img),
                'regions': [{'id': 'r1', 'box': [0, 0, 1000, 1000]}],
            }).encode('utf-8')

        rec_server = service.WorkerServer(('127.0.0.1', 0), service.Handler)
        rec_thread = threading.Thread(target=rec_server.serve_forever, daemon=True)
        rec_thread.start()
        try:
            rec_port = rec_server.server_address[1]
            with (
                mock.patch.object(service, 'WORKER_SECRET', secret_text.encode('ascii')),
                mock.patch.object(service.Handler, 'reader', reader),
            ):
                status, data = post_json(rec_port, '/recognize', secret_text, recognize_body(gpu_lost_img))
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'gpu-failed'})

                status, data = post_json(rec_port, '/recognize', secret_text, recognize_body(boom_img))
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'Bộ đọc ảnh gặp lỗi. Kiểm tra runtime và mô hình.'})
                self.assertNotIn('internal-ocr-secret-boom', data['error'])

                status, data = post_json(rec_port, '/recognize', secret_text, recognize_body(ok_img))
                self.assertEqual(status, 200)
                self.assertEqual(data['regions'][0]['original'], '玉')
        finally:
            rec_server.shutdown()
            rec_server.server_close()
            rec_thread.join(timeout=5)
        self.assertEqual(seeing_ocr.seen, [['あ'], ['王'], ['玉']])

        # 2) /detect through the real ctd_service.CTDHandler
        class _SeeingDetector:
            def __init__(self):
                self.seen = []

            def detect(self, image, include_mask=False):
                shown = see(image)
                self.seen.append(shown)
                if shown == 'あ':
                    raise GpuLost('gpu-failed')
                if shown == '王':
                    raise RuntimeError('internal-detector-secret-boom')
                return {
                    'regions': [],
                    'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False},
                }

        seeing_detector = _SeeingDetector()

        def detect_body(img):
            return json.dumps({
                'contractVersion': '1',
                'sourceLanguage': 'ja',
                'image': png_data_url(img),
            }).encode('utf-8')

        det_server = service.WorkerServer(('127.0.0.1', 0), ctd_service.CTDHandler)
        det_thread = threading.Thread(target=det_server.serve_forever, daemon=True)
        det_thread.start()
        try:
            det_port = det_server.server_address[1]
            with (
                mock.patch.object(service, 'WORKER_SECRET', secret_text.encode('ascii')),
                mock.patch.object(ctd_service.CTDHandler, 'reader', seeing_detector),
            ):
                status, data = post_json(det_port, '/detect', secret_text, detect_body(gpu_lost_img))
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'gpu-failed'})

                status, data = post_json(det_port, '/detect', secret_text, detect_body(boom_img))
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'Detector inference failed. Check its local runtime.'})
                self.assertNotIn('internal-detector-secret-boom', data['error'])

                status, data = post_json(det_port, '/detect', secret_text, detect_body(ok_img))
                self.assertEqual(status, 200)
                self.assertEqual(data['regions'], [])
                self.assertEqual(data['execution']['device'], 'gpu')
        finally:
            det_server.shutdown()
            det_server.server_close()
            det_thread.join(timeout=5)
        self.assertEqual(seeing_detector.seen, ['あ', '王', '玉'])


if __name__ == '__main__':
    unittest.main()
