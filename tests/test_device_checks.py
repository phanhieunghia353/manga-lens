"""Device-check contracts for PPBackend, OnnxOCR, NativeCudaOCR, and service /health using fakes only."""
from collections import OrderedDict
import contextlib
import http.client
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest import mock

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'reader'))

from detector_catalog import PPBackend
import ocr_backend
from ocr_backend import NativeCudaOCR, OnnxOCR
from ocr_device_selection import BackendUnavailable, DeviceCandidate
import ocr_gpu_helpers
from ocr_graph import CapacityExceeded
if 'service' not in sys.modules:  # read once, by whichever test imports it first
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret'
import service  # noqa: E402


DML_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
CUDA_CANDIDATE = DeviceCandidate('cuda-native', 0, 'nvidia', 'GPU', 'cuda:0')


def _pp_backend(output_dir, boxes):
    backend = PPBackend.__new__(PPBackend)
    backend.candidate = DML_CANDIDATE
    backend.output = Path(output_dir)
    backend.model = None
    backend.session = None
    backend.runtime_errors = ()
    backend.evidence = None
    backend.polygons = lambda image: {
        'boxes': np.asarray(boxes, dtype=np.float32),
        'scores': np.full(len(boxes), 0.9, dtype=np.float32),
    }
    return backend


def _onnx_ocr(backend_name='directml'):
    backend = OnnxOCR.__new__(OnnxOCR)
    backend.candidate = DML_CANDIDATE if backend_name == 'directml' else CPU_CANDIDATE
    backend.lock = threading.RLock()
    backend.closed = False
    backend.profiling = True
    backend.sessions = OrderedDict()
    backend.builds = []
    backend.profiles = [{'sha256': 'fake-sha', 'evidence': {'execution': 'gpu-provider-observed'}}]
    backend.runtime_errors = ()
    return backend


class PPBackendPreflightTests(unittest.TestCase):
    def test_directml_refuses_missing_or_misplaced_box_even_with_gpu_profile(self):
        cases = (
            ('no_box', np.zeros((0, 4, 2), dtype=np.float32)),
            ('wrong_box', [[[0, 0], [30, 0], [30, 30], [0, 30]]]),
        )
        for label, boxes in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                backend = _pp_backend(tmp, boxes)
                profile_path = Path(tmp) / 'profile.json'
                with (
                    mock.patch.object(backend, '_open_session', return_value=SimpleNamespace(tag='profiled')),
                    mock.patch.object(
                        ocr_gpu_helpers,
                        'finish_profile',
                        return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                    ),
                ):
                    with self.assertRaises(BackendUnavailable):
                        backend.preflight()

    def test_directml_accepts_expected_box_and_reopens_without_profiling_after_drop(self):
        right_box = [[[94, 29], [162, 29], [162, 219], [94, 219]]]
        with tempfile.TemporaryDirectory() as tmp:
            backend = _pp_backend(tmp, right_box)
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(tag='profiled')
            runtime_session = SimpleNamespace(tag='runtime')
            open_calls = []
            polygon_sessions = []

            def fake_open(prefix):
                open_calls.append((prefix, backend.session))
                return profiled_session if prefix is not None else runtime_session

            def fake_polygons(image):
                polygon_sessions.append(backend.session)
                return {
                    'boxes': np.asarray(right_box, dtype=np.float32),
                    'scores': np.full(len(right_box), 0.9, dtype=np.float32),
                }

            backend.polygons = fake_polygons

            with (
                mock.patch.object(backend, '_open_session', side_effect=fake_open),
                mock.patch.object(
                    ocr_gpu_helpers,
                    'finish_profile',
                    return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                ),
            ):
                backend.preflight()

            self.assertEqual(len(open_calls), 2)
            self.assertEqual(open_calls[0], (Path(tmp) / 'preflight', None))
            self.assertEqual(open_calls[1], (None, None))
            self.assertEqual(polygon_sessions, [profiled_session, runtime_session])
            self.assertIs(backend.session, runtime_session)
            self.assertEqual(backend.evidence, {'execution': 'gpu-provider-observed'})

    def test_directml_refuses_when_reopened_runtime_session_loses_test_text(self):
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        empty_box = np.zeros((0, 4, 2), dtype=np.float32)
        with tempfile.TemporaryDirectory() as tmp:
            backend = _pp_backend(tmp, right_box)
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(tag='profiled')
            runtime_session = SimpleNamespace(tag='runtime')

            def fake_open(prefix):
                return profiled_session if prefix is not None else runtime_session

            def fake_polygons(image):
                boxes = right_box if backend.session is profiled_session else empty_box
                return {
                    'boxes': boxes,
                    'scores': np.full(len(boxes), 0.9, dtype=np.float32),
                }

            backend.polygons = fake_polygons

            with (
                mock.patch.object(backend, '_open_session', side_effect=fake_open),
                mock.patch.object(
                    ocr_gpu_helpers,
                    'finish_profile',
                    return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                ),
            ):
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()

    def test_directml_preflight_checks_profiled_and_reopened_sessions_via_run(self):
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        empty_box = np.zeros((0, 4, 2), dtype=np.float32)

        def make_pp(tmp, outputs_by_tag):
            def fake_processor(*, images, return_tensors):
                return {
                    'pixel_values': SimpleNamespace(numpy=lambda: np.zeros((1, 3, 16, 16), dtype=np.float32)),
                    'target_sizes': [(images.height, images.width)],
                }

            def fake_post_process(outputs, target_sizes=None, **kwargs):
                tag = 'profiled' if float(outputs.last_hidden_state[0, 0, 0]) > 0.5 else 'runtime'
                boxes = outputs_by_tag[tag]
                return [{'boxes': boxes, 'scores': np.full(len(boxes), 0.9, dtype=np.float32)}]

            fake_processor.post_process_object_detection = fake_post_process

            backend = PPBackend.__new__(PPBackend)
            backend.candidate = DML_CANDIDATE
            backend.output = Path(tmp)
            backend.model = None
            backend.session = None
            backend.runtime_errors = ()
            backend.evidence = None
            backend.torch = SimpleNamespace(
                inference_mode=contextlib.nullcontext,
                from_numpy=lambda arr: arr.copy(),
            )
            backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
            backend.processor = fake_processor
            return backend

        with tempfile.TemporaryDirectory() as tmp:
            profile_path = Path(tmp) / 'profile.json'
            calls = {'profiled': 0, 'runtime': 0}
            profiled_session = SimpleNamespace(
                run=lambda _n, _i: (calls.__setitem__('profiled', calls['profiled'] + 1) or [np.ones((1, 1, 6), dtype=np.float32)])
            )
            runtime_session = SimpleNamespace(
                run=lambda _n, _i: (calls.__setitem__('runtime', calls['runtime'] + 1) or [np.zeros((1, 1, 6), dtype=np.float32)])
            )
            backend = make_pp(tmp, {'profiled': right_box, 'runtime': right_box})
            with (
                mock.patch.object(backend, '_open_session', side_effect=lambda p: profiled_session if p is not None else runtime_session),
                mock.patch.object(ocr_gpu_helpers, 'finish_profile', return_value=(profile_path, {'execution': 'gpu-provider-observed'})),
            ):
                backend.preflight()
            self.assertEqual(calls, {'profiled': 1, 'runtime': 1})
            self.assertIs(backend.session, runtime_session)

        with tempfile.TemporaryDirectory() as tmp:
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(run=lambda _n, _i: [np.ones((1, 1, 6), dtype=np.float32)])
            runtime_session = SimpleNamespace(run=lambda _n, _i: [np.zeros((1, 1, 6), dtype=np.float32)])
            backend = make_pp(tmp, {'profiled': right_box, 'runtime': empty_box})
            with (
                mock.patch.object(backend, '_open_session', side_effect=lambda p: profiled_session if p is not None else runtime_session),
                mock.patch.object(ocr_gpu_helpers, 'finish_profile', return_value=(profile_path, {'execution': 'gpu-provider-observed'})),
            ):
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()


class PPBackendPolygonsTests(unittest.TestCase):
    def _make_backend(self, candidate, outputs_iter):
        def fake_post_process(outputs, target_sizes=None, **kwargs):
            return [next(outputs_iter)]

        def fake_processor(*, images, return_tensors):
            return {
                'pixel_values': SimpleNamespace(numpy=lambda: np.zeros((1, 3, 16, 16), dtype=np.float32)),
                'target_sizes': [(16, 16)],
            }

        fake_processor.post_process_object_detection = fake_post_process

        backend = PPBackend.__new__(PPBackend)
        backend.candidate = candidate
        backend.runtime_errors = ()
        backend.torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
        backend.processor = fake_processor
        run_calls = []
        if candidate.backend == 'cpu':
            backend.session = None

            def fake_model(**batch):
                run_calls.append(batch)
                return SimpleNamespace(last_hidden_state=np.zeros((1, 1, 6), dtype=np.float32))

            backend.model = fake_model
        else:
            backend.model = None

            def fake_run(_names, inputs):
                run_calls.append(inputs)
                return [np.zeros((1, 1, 6), dtype=np.float32)]

            backend.session = SimpleNamespace(run=fake_run)
        return backend, run_calls

    def test_directml_clips_borderline_scores_to_unit_interval(self):
        raw = np.array([[[-0.005, 0.0, 0.25, 0.75, 1.0, 1.005]]], dtype=np.float32)
        expected = np.array([[[0.0, 0.0, 0.25, 0.75, 1.0, 1.0]]], dtype=np.float32)
        captured = {}

        def fake_post_process(outputs, target_sizes=None, **kwargs):
            captured['last_hidden_state'] = outputs.last_hidden_state
            captured['target_sizes'] = target_sizes
            return [{
                'boxes': np.array([[[10, 10], [20, 10], [20, 20], [10, 20]]], dtype=np.float32),
                'scores': np.array([0.9], dtype=np.float32),
            }]

        def fake_processor(*, images, return_tensors):
            return {
                'pixel_values': SimpleNamespace(numpy=lambda: np.zeros((1, 3, 16, 16), dtype=np.float32)),
                'target_sizes': [(16, 16)],
            }

        fake_processor.post_process_object_detection = fake_post_process

        backend = PPBackend.__new__(PPBackend)
        backend.candidate = DML_CANDIDATE
        backend.model = None
        backend.runtime_errors = ()
        backend.torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
        backend.processor = fake_processor
        backend.session = SimpleNamespace(run=lambda _names, _inputs: [raw])

        backend.polygons(Image.new('RGB', (16, 16), 'white'))

        self.assertIn('last_hidden_state', captured)
        self.assertTrue(np.array_equal(captured['last_hidden_state'], expected))

    def test_directml_empty_result_only_runs_model_once(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        backend, run_calls = self._make_backend(DML_CANDIDATE, iter([empty]))
        result = backend.polygons(Image.new('RGB', (16, 16), 'white'))
        self.assertEqual(len(result['boxes']), 0)
        self.assertEqual(len(run_calls), 1)

    def test_cpu_empty_result_only_runs_model_once(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        backend, run_calls = self._make_backend(CPU_CANDIDATE, iter([empty]))
        result = backend.polygons(Image.new('RGB', (16, 16), 'white'))
        self.assertEqual(len(result['boxes']), 0)
        self.assertEqual(len(run_calls), 1)

    def test_directml_check_passes_when_known_box_found_and_raises_when_missing(self):
        right_box = {
            'boxes': np.array([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32),
            'scores': np.array([0.95], dtype=np.float32),
        }
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        ok_backend, ok_calls = self._make_backend(DML_CANDIDATE, iter([right_box]))
        ok_backend.check()
        self.assertEqual(len(ok_calls), 1)

        bad_backend, bad_calls = self._make_backend(DML_CANDIDATE, iter([empty]))
        with self.assertRaises(BackendUnavailable):
            bad_backend.check()
        self.assertEqual(len(bad_calls), 1)


class FinishProfileTests(unittest.TestCase):
    def test_runtime_error_from_end_profiling_becomes_backend_unavailable(self):
        session = SimpleNamespace(end_profiling=mock.MagicMock(side_effect=RuntimeError('profile failed')))
        with self.assertRaises(BackendUnavailable) as ctx:
            ocr_gpu_helpers.finish_profile(session, 'directml')
        self.assertIn('profile failed', str(ctx.exception))


class DiscoverHardwareTests(unittest.TestCase):
    def test_nvidia_adapter_with_torch_without_cuda_logs_cuda_to_stderr(self):
        nvidia_adapter = {
            'index': 0,
            'name': 'NVIDIA GeForce',
            'vendorId': 0x10DE,
            'vendor': 'nvidia',
            'deviceId': 1,
            'luid': '0:1',
            'software': False,
            'dedicatedVideoBytes': 8 << 30,
            'sharedSystemBytes': 0,
        }
        fake_torch = SimpleNamespace(
            version=SimpleNamespace(cuda=None, hip=None),
            cuda=SimpleNamespace(is_available=lambda: False),
        )
        ort = SimpleNamespace(get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'])
        stderr = io.StringIO()

        with (
            mock.patch.object(ocr_backend, 'dxgi_adapters', return_value=[nvidia_adapter]),
            mock.patch.dict(sys.modules, {'torch': fake_torch}),
            mock.patch('sys.stderr', stderr),
        ):
            hardware = ocr_backend.discover_hardware(ort)

        self.assertEqual(hardware['cudaDevices'], [])
        self.assertTrue(any('CUDA' in line for line in stderr.getvalue().splitlines()))

    def test_intel_only_adapter_writes_nothing_and_does_not_import_torch(self):
        intel_adapter = {
            'index': 0,
            'name': 'Intel Arc',
            'vendorId': 0x8086,
            'vendor': 'intel',
            'deviceId': 1,
            'luid': '0:2',
            'software': False,
            'dedicatedVideoBytes': 0,
            'sharedSystemBytes': 8 << 30,
        }
        ort = SimpleNamespace(get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'])
        stderr = io.StringIO()
        real_import = __import__

        def guard_import(name, *args, **kwargs):
            if name == 'torch' or name.startswith('torch.'):
                raise AssertionError('discover_hardware must not import torch for Intel-only adapters')
            return real_import(name, *args, **kwargs)

        with (
            mock.patch.object(ocr_backend, 'dxgi_adapters', return_value=[intel_adapter]),
            mock.patch('builtins.__import__', side_effect=guard_import),
            mock.patch('sys.stderr', stderr),
        ):
            hardware = ocr_backend.discover_hardware(ort)

        self.assertEqual(hardware['cudaDevices'], [])
        self.assertEqual(stderr.getvalue(), '')


class OnnxOCRPreflightTests(unittest.TestCase):
    def test_directml_refuses_wrong_reading_and_capacity_exceeded(self):
        for outcome in ([{'text': '玉'}], CapacityExceeded('overflow')):
            with self.subTest(outcome=outcome):
                backend = _onnx_ocr('directml')
                with (
                    mock.patch.object(backend, 'read_many', side_effect=[outcome] if isinstance(outcome, Exception) else None, return_value=None if isinstance(outcome, Exception) else outcome),
                    mock.patch.object(backend, '_retire'),
                    mock.patch.object(backend, '_fingerprint', return_value='fp-1'),
                ):
                    with self.assertRaises(BackendUnavailable):
                        backend.preflight()
                self.assertFalse(backend.profiling)

    def test_directml_accepts_expected_reading(self):
        backend = _onnx_ocr('directml')
        with (
            mock.patch.object(backend, 'read_many', return_value=[{'text': '王'}]),
            mock.patch.object(backend, '_retire'),
            mock.patch.object(backend, '_fingerprint', return_value='fp-ok') as fp_mock,
        ):
            backend.preflight()
        self.assertFalse(backend.profiling)
        self.assertEqual(backend.fingerprint, 'fp-ok')
        fp_mock.assert_called_once()


class OnnxOCRSessionTests(unittest.TestCase):
    def _backend(self):
        backend = _onnx_ocr('directml')
        backend.profiling = False
        backend.cache_size = 4
        backend.threads = 4
        backend.ort = SimpleNamespace()
        backend.assets = SimpleNamespace(model='nar-r16', graph=Path('model.onnx'), folder=Path('.'))
        return backend

    def test_create_session_value_error_becomes_backend_unavailable(self):
        backend = self._backend()
        with mock.patch.object(ocr_backend, 'create_session', side_effect=ValueError('DmlExecutionProvider missing')):
            with self.assertRaises(BackendUnavailable):
                backend._session(None)
        self.assertEqual(backend.sessions, OrderedDict())

    def test_create_session_success_caches_and_returns_session(self):
        backend = self._backend()
        fake_session = SimpleNamespace(tag='ok')
        with mock.patch.object(ocr_backend, 'create_session', return_value=fake_session):
            got = backend._session(None)
        self.assertIs(got, fake_session)
        self.assertIs(backend.sessions[None], fake_session)


class NativeCudaPreflightAndErrorTests(unittest.TestCase):
    def _native_charspot(self, read_many_fn):
        backend = NativeCudaOCR.__new__(NativeCudaOCR)
        backend.candidate = CUDA_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.assets = SimpleNamespace(model='charspot-small')
        backend.api = SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
        backend.obj = SimpleNamespace(read_many=read_many_fn)
        return backend

    def test_preflight_refuses_reading_other_than_expected(self):
        backend = self._native_charspot(lambda images: [{'text': '玉'}])
        with self.assertRaises(BackendUnavailable):
            backend.preflight()

    def test_charspot_plain_value_error_becomes_backend_unavailable(self):
        backend = self._native_charspot(mock.MagicMock(side_effect=ValueError('bad numbers')))
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(BackendUnavailable):
            backend.read_many([image])


class OnnxOCRCharspotDecodeErrorTests(unittest.TestCase):
    def _charspot_onnx(self, backend_name, *, result_fn=None):
        backend = _onnx_ocr(backend_name)
        backend.assets = SimpleNamespace(
            model='charspot-small',
            vocab=SimpleNamespace(),
            manifest={'candidateCapacity': 64, 'characterCapacity': 32},
            core=SimpleNamespace(
                preprocess=lambda image: (np.zeros((3, 16, 16), dtype=np.float32), (1.0, 1.0)),
                result=result_fn or (lambda *args: {'text': 'ok', 'chars': []}),
            ),
        )
        if backend_name == 'directml':
            prediction = [np.zeros(1, dtype=np.float32)]
        else:
            prediction = (
                np.zeros((1, 4), dtype=np.float32),
                np.zeros((1,), dtype=np.float32),
                np.zeros((1,), dtype=np.int64),
                np.zeros((1,), dtype=np.int64),
            )
        backend._session = lambda shape: SimpleNamespace(run=lambda _names, _inputs: prediction)
        return backend

    def test_directml_capacity_exceeded_stays_capacity_exceeded(self):
        backend = self._charspot_onnx('directml')
        image = Image.new('RGB', (16, 16), 'white')
        with mock.patch.object(ocr_backend, 'decode_charspot_values', side_effect=CapacityExceeded('limit')):
            with self.assertRaises(CapacityExceeded) as ctx:
                backend.read_many([image])
        self.assertIs(type(ctx.exception), CapacityExceeded)

    def test_directml_value_error_becomes_backend_unavailable(self):
        backend = self._charspot_onnx('directml')
        image = Image.new('RGB', (16, 16), 'white')
        with mock.patch.object(ocr_backend, 'decode_charspot_values', side_effect=ValueError('bad gpu values')):
            with self.assertRaises(BackendUnavailable):
                backend.read_many([image])

    def test_cpu_value_error_stays_value_error(self):
        backend = self._charspot_onnx('cpu', result_fn=mock.MagicMock(side_effect=ValueError('bad cpu decode')))
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(ValueError) as ctx:
            backend.read_many([image])
        self.assertIs(type(ctx.exception), ValueError)


class ServiceHealthTests(unittest.TestCase):
    def _get_health(self, reader):
        class TestHandler(service.Handler):
            pass

        TestHandler.reader = reader
        server = service.WorkerServer(('127.0.0.1', 0), TestHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
            try:
                conn.request('GET', '/health', headers={'Host': f'127.0.0.1:{port}'})
                response = conn.getresponse()
                payload = json.loads(response.read().decode('utf-8'))
                return response.status, payload
            finally:
                conn.close()
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def _reader(self, health_side_effect):
        reader = service.Reader.__new__(service.Reader)
        reader.component = 'ocr'
        reader.device = 'cpu'
        reader.models = {}
        reader.ocr = SimpleNamespace(health=mock.MagicMock(side_effect=health_side_effect))
        return reader

    def test_health_ready_reflects_ocr_health_and_calls_ocr_info_once(self):
        for ready in (False, True):
            with self.subTest(ready=ready):
                snapshot = {
                    'ready': ready,
                    'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False},
                }
                reader = self._reader([snapshot])
                with mock.patch.object(reader, 'ocr_info', wraps=reader.ocr_info) as info_spy:
                    status, body = self._get_health(reader)
                self.assertEqual(status, 200)
                self.assertIs(body['ready'], ready)
                self.assertEqual(body['execution'], snapshot['execution'])
                self.assertEqual(body['ocr'], snapshot)
                info_spy.assert_called_once()

    def test_health_uses_single_snapshot_for_execution_and_ocr(self):
        first = {'ready': True, 'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False}}
        second = {'ready': False, 'execution': {'backend': 'cpu', 'device': 'cpu', 'gpuLost': True}}
        reader = self._reader([first, second])
        with mock.patch.object(reader, 'ocr_info', wraps=reader.ocr_info) as info_spy:
            status, body = self._get_health(reader)
        self.assertEqual(status, 200)
        self.assertIs(body['ready'], True)
        self.assertEqual(body['execution'], first['execution'])
        self.assertEqual(body['ocr'], first)
        info_spy.assert_called_once()


if __name__ == '__main__':
    unittest.main()
