"""GPU-loss contracts for NativeCudaOCR and broken-stderr fallback across OCR, detector, and restorer."""
from pathlib import Path
import sys
import threading
from types import SimpleNamespace
import unittest
from unittest import mock

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'reader'))

from detector_catalog import PPDetector
from ocr_backend import NativeCudaOCR
from ocr_device_selection import BackendUnavailable, DeviceCandidate, DeviceEngine
from ocr_graph import CapacityExceeded
from ocr_runtime import CatalogOCR
from restorer import Restorer


CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
DML_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
CUDA_CANDIDATE = DeviceCandidate('cuda-native', 0, 'nvidia', 'GPU', 'cuda:0')


class _BrokenStream:
    def __init__(self, make_exc):
        self._make_exc = make_exc

    def write(self, text):
        raise self._make_exc()

    def flush(self):
        raise self._make_exc()


def _broken_streams():
    return (
        ('oserror', lambda: OSError('broken stdout')),
        ('unicode_encode_error', lambda: UnicodeEncodeError('cp1252', 'x', 0, 1, 'cannot encode')),
    )


def _native_cuda_ocr(model='charspot-small', *, obj=None, api=None, closed=False):
    backend = NativeCudaOCR.__new__(NativeCudaOCR)
    backend.candidate = CUDA_CANDIDATE
    backend.lock = threading.RLock()
    backend.closed = closed
    backend.api = api or SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
    if model == 'charspot-small':
        backend.assets = SimpleNamespace(model='charspot-small')
        backend.obj = obj or SimpleNamespace(read_many=lambda images: [{'text': 'a'} for _ in images])
    else:
        vocab = SimpleNamespace(eos=6817, decode=lambda ids: ['a' for _ in ids])
        backend.assets = SimpleNamespace(model='nar-r16', vocab=vocab)
        backend.obj = obj or SimpleNamespace(ids=lambda images: np.zeros((len(images), 161), dtype=np.int64))
    return backend


class NativeCudaOCRGpuLossTests(unittest.TestCase):
    def test_model_runtime_error_becomes_backend_unavailable(self):
        image = Image.new('RGB', (16, 16), 'white')
        charspot = _native_cuda_ocr(
            'charspot-small',
            obj=SimpleNamespace(read_many=mock.MagicMock(side_effect=RuntimeError('cuda error'))),
        )
        with self.assertRaises(BackendUnavailable):
            charspot.read_many([image])

        nar = _native_cuda_ocr(
            'nar-r16',
            obj=SimpleNamespace(ids=mock.MagicMock(side_effect=RuntimeError('cuda error'))),
        )
        with self.assertRaises(BackendUnavailable):
            nar.read_many([image])

    def test_api_synchronize_runtime_error_becomes_backend_unavailable(self):
        image = Image.new('RGB', (16, 16), 'white')
        for model in ('charspot-small', 'nar-r16'):
            with self.subTest(model=model):
                backend = _native_cuda_ocr(
                    model,
                    api=SimpleNamespace(device='cuda:0', synchronize=mock.MagicMock(side_effect=RuntimeError('sync failed'))),
                )
                with self.assertRaises(BackendUnavailable):
                    backend.read_many([image])

    def test_too_many_images_stays_value_error(self):
        image = Image.new('RGB', (16, 16), 'white')
        too_many = _native_cuda_ocr('charspot-small')
        with self.assertRaises(ValueError) as ctx:
            too_many.read_many([image] * 1201)
        self.assertIs(type(ctx.exception), ValueError)

    def test_invalid_output_or_count_mismatch_becomes_backend_unavailable(self):
        image = Image.new('RGB', (16, 16), 'white')
        for bad_ids in (
            np.zeros((1, 10), dtype=np.int64),
            np.full((1, 161), 6818, dtype=np.int64),
            np.full((1, 161), -1, dtype=np.int64),
            np.zeros((1, 161), dtype=np.float32),
        ):
            nar = _native_cuda_ocr('nar-r16', obj=SimpleNamespace(ids=lambda images, arr=bad_ids: arr))
            with self.assertRaises(BackendUnavailable):
                nar.read_many([image])

        mismatch = _native_cuda_ocr('charspot-small', obj=SimpleNamespace(read_many=lambda images: []))
        with self.assertRaises(BackendUnavailable):
            mismatch.read_many([image])

    def test_capacity_exceeded_stays_capacity_exceeded(self):
        image = Image.new('RGB', (16, 16), 'white')
        backend = _native_cuda_ocr(
            'charspot-small',
            obj=SimpleNamespace(read_many=mock.MagicMock(side_effect=CapacityExceeded('limit'))),
        )
        with self.assertRaises(CapacityExceeded):
            backend.read_many([image])

    def test_closed_backend_raises_plain_runtime_error_not_backend_unavailable(self):
        self.assertTrue(issubclass(BackendUnavailable, RuntimeError))
        image = Image.new('RGB', (16, 16), 'white')
        backend = _native_cuda_ocr('charspot-small', closed=True)
        with self.assertRaises(RuntimeError) as ctx:
            backend.read_many([image])
        self.assertIs(type(ctx.exception), RuntimeError)
        self.assertNotIsInstance(ctx.exception, BackendUnavailable)


class BrokenStderrFallbackTests(unittest.TestCase):
    def _catalog_ocr_worker(self):
        item = CatalogOCR.__new__(CatalogOCR)
        item.lock = threading.RLock()
        item.failure = None
        item.settings = {'device': 'auto'}
        item.assets = SimpleNamespace(
            model='charspot-small',
            source={'name': 'CharSpot small', 'revision': 'r1', 'license': 'MIT'},
        )
        events = []

        def gpu_read(images):
            raise BackendUnavailable('dml lost')

        gpu_backend = SimpleNamespace(
            candidate=DML_CANDIDATE,
            fingerprint='gpu-fp',
            read_many=gpu_read,
            close=lambda: events.append('gpu-closed'),
        )

        def opener(device):
            if device == 'cpu':
                events.append('cpu-opened')
                backend = SimpleNamespace(
                    candidate=CPU_CANDIDATE,
                    fingerprint='cpu-fp',
                    read_many=lambda images: [{'text': 'cpu'} for _ in images],
                    close=lambda: events.append('cpu-closed'),
                )
                return backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        item.engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='cpu')
        return item, events

    def _pp_detector(self):
        detector = PPDetector.__new__(PPDetector)
        detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'}
        detector.lock = threading.Lock()
        detector.layout = SimpleNamespace(
            is_degenerate=lambda *a: False,
            adapt=lambda img, data: {'regions': [], 'mask': np.zeros((img.height, img.width), np.uint8)},
        )
        detector.assets = SimpleNamespace(
            entry={
                'revision': 'rev-1',
                'layoutRevision': 'pp-layout-mask-v3',
                'name': 'PP-OCRv6 small',
                'license': 'Apache-2.0',
            }
        )
        events = []
        empty_polygons = {'boxes': np.zeros((0, 4, 2), np.float32), 'scores': np.zeros((0,), np.float32)}

        def gpu_polygons(image):
            raise BackendUnavailable('dml lost')

        def cpu_polygons(image):
            events.append('cpu-polygons')
            return empty_polygons

        gpu_backend = SimpleNamespace(
            candidate=DML_CANDIDATE,
            polygons=gpu_polygons,
            close=lambda: events.append('gpu-closed'),
        )

        def opener(device):
            if device == 'cpu':
                events.append('cpu-opened')
                cpu_backend = SimpleNamespace(
                    candidate=CPU_CANDIDATE,
                    polygons=cpu_polygons,
                    close=lambda: events.append('cpu-closed'),
                )
                return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        detector.engine = DeviceEngine('Detector', 'auto', opener, cpu_backend='pytorch')
        return detector, events

    def _restorer(self):
        class _StubBackend:
            def __init__(self, candidate, predict_fn):
                self.candidate = candidate
                self._predict_fn = predict_fn
                self.closed = False

            def predict(self, pixels, mask):
                return self._predict_fn(pixels, mask)

            def close(self):
                self.closed = True

        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (_ for _ in ()).throw(BackendUnavailable('dml lost')),
        )
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: px)

        def info(device, candidate):
            return {
                'model': 'lama',
                'requestedDevice': device,
                'selected': candidate.as_dict(),
                'fallbacks': [],
                'fallbackToCPU': candidate.backend == 'cpu' and device == 'auto',
                'fallbackReason': None,
            }

        class _R(Restorer):
            def _open(self, device):
                if device == 'auto':
                    return gpu_backend, info(device, DML_CANDIDATE)
                return cpu_backend, info(device, CPU_CANDIDATE)

        return _R('auto'), gpu_backend, cpu_backend

    def _restorer_page(self):
        image = Image.new('RGB', (80, 80), (200, 200, 200))
        probability = np.zeros((80, 80), np.uint8)
        probability[10:30, 10:30] = 255
        regions = [{
            'id': 'r1',
            'box': [125.0, 125.0, 250.0, 250.0],
            'textLines': [{'id': 'l1', 'polygon': [[125.0, 125.0], [375.0, 125.0], [375.0, 375.0], [125.0, 375.0]]}],
        }]
        return image, probability, regions

    def test_catalog_ocr_switches_to_cpu_when_stderr_fails(self):
        for label, make_exc in _broken_streams():
            with self.subTest(stream_error=label):
                item, events = self._catalog_ocr_worker()
                with mock.patch('sys.stderr', _BrokenStream(make_exc)):
                    results, info = item.read_many_with_info(['lost'])
                self.assertEqual(results, [{'text': 'cpu'}])
                self.assertEqual(info['execution']['device'], 'cpu')
                self.assertTrue(info['execution']['gpuLost'])
                self.assertIs(item.engine.state.backend.candidate, CPU_CANDIDATE)
                self.assertEqual(item.health()['execution']['device'], 'cpu')
                self.assertEqual(events, ['gpu-closed', 'cpu-opened'])

    def test_pp_detector_switches_to_cpu_when_stderr_fails(self):
        image = Image.new('RGB', (16, 16), 'white')
        for label, make_exc in _broken_streams():
            with self.subTest(stream_error=label):
                detector, events = self._pp_detector()
                with mock.patch('sys.stderr', _BrokenStream(make_exc)):
                    result = detector.detect(image)
                self.assertEqual(result['execution']['device'], 'cpu')
                self.assertTrue(result['execution']['gpuLost'])
                self.assertEqual(detector.engine.execution()['device'], 'cpu')
                self.assertIs(detector.engine.state.backend.candidate, CPU_CANDIDATE)
                self.assertIn('gpu-closed', events)
                self.assertLess(events.index('gpu-closed'), events.index('cpu-opened'))
                self.assertEqual(events.count('cpu-opened'), 1)
                self.assertEqual(events.count('cpu-polygons'), 1)

    def test_restorer_switches_to_cpu_when_stderr_fails(self):
        image, probability, regions = self._restorer_page()
        for label, make_exc in _broken_streams():
            with self.subTest(stream_error=label):
                r, gpu_backend, cpu_backend = self._restorer()
                with mock.patch('sys.stderr', _BrokenStream(make_exc)):
                    res = r.restore(image, probability, regions)
                self.assertTrue(gpu_backend.closed)
                self.assertIs(r.engine.state.backend, cpu_backend)
                self.assertEqual(res['execution']['device'], 'cpu')
                self.assertEqual(res['execution']['backend'], 'onnxruntime')
                self.assertTrue(res['execution']['gpuLost'])
                self.assertEqual(r.health()['execution']['device'], 'cpu')
                self.assertTrue(r.health()['fallbackReason'])


class CatalogOCREmptyTextCheckTests(unittest.TestCase):
    def _worker(self, mode, gpu_read_fn, cpu_read_fn=None, *, gpu_candidate=DML_CANDIDATE):
        item = CatalogOCR.__new__(CatalogOCR)
        item.lock = threading.RLock()
        item.failure = None
        item.settings = {'device': mode}
        item.assets = SimpleNamespace(
            model='charspot-small',
            source={'name': 'CharSpot small', 'revision': 'r1', 'license': 'MIT'},
        )
        events = []
        gpu_backend = SimpleNamespace(
            candidate=gpu_candidate,
            fingerprint='gpu-fp',
            read_many=gpu_read_fn,
            close=lambda: events.append('gpu-closed'),
        )
        cpu_fn = cpu_read_fn or (lambda images: [{'text': f'cpu:{i}'} for i in range(len(images))])
        cpu_backend = SimpleNamespace(
            candidate=CPU_CANDIDATE,
            fingerprint='cpu-fp',
            read_many=cpu_fn,
            close=lambda: events.append('cpu-closed'),
        )

        def opener(device):
            if device == 'cpu':
                events.append('cpu-opened')
                return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        item.engine = DeviceEngine('OCR', mode, opener, cpu_backend='cpu')
        return item, events

    def test_gpu_empty_batch_readings_accepted_when_test_picture_reads_expected(self):
        calls = []

        def gpu_read(images):
            calls.append(tuple(images))
            if len(calls) == 1:
                return [{'text': ''} for _ in images]
            return [{'text': '王'}]

        item, events = self._worker('auto', gpu_read)
        results, info = item.read_many_with_info(['a', 'b'])
        self.assertEqual(results, [{'text': ''}, {'text': ''}])
        self.assertEqual(info['execution']['device'], 'gpu')
        self.assertFalse(info['execution']['gpuLost'])
        self.assertEqual(len(calls), 2)
        self.assertEqual(len(calls[1]), 1)
        self.assertEqual(calls[1][0].size, (64, 64))
        self.assertEqual(events, [])

    def test_auto_reruns_whole_batch_on_cpu_when_test_picture_fails(self):
        gpu_calls = []
        cpu_calls = []

        def gpu_read(images):
            gpu_calls.append(tuple(images))
            if len(gpu_calls) == 1:
                return [{'text': ''} for _ in images]
            return [{'text': '玉'}]

        def cpu_read(images):
            cpu_calls.append(tuple(images))
            return [{'text': f'cpu:{img}'} for img in images]

        item, events = self._worker('auto', gpu_read, cpu_read)
        results, info = item.read_many_with_info(['first', 'second'])
        self.assertEqual(results, [{'text': 'cpu:first'}, {'text': 'cpu:second'}])
        self.assertEqual(cpu_calls, [('first', 'second')])
        self.assertEqual(info['execution']['device'], 'cpu')
        self.assertTrue(info['execution']['gpuLost'])
        self.assertEqual(events, ['gpu-closed', 'cpu-opened'])

    def test_manual_gpu_raises_backend_unavailable_when_test_picture_fails(self):
        gpu_calls = []

        def gpu_read(images):
            gpu_calls.append(tuple(images))
            if len(gpu_calls) == 1:
                return [{'text': ''} for _ in images]
            return [{'text': ''}]

        item, events = self._worker('gpu', gpu_read)
        with self.assertRaises(BackendUnavailable):
            item.read_many_with_info(['first', 'second'])
        self.assertEqual(events, [])

    def test_no_extra_read_for_non_empty_text_empty_batch_or_cpu(self):
        for label, mode, candidate, images, reply in (
            ('non_empty_text', 'auto', DML_CANDIDATE, ['a', 'b'], [{'text': ''}, {'text': 'あ'}]),
            ('empty_batch', 'auto', DML_CANDIDATE, [], []),
            ('cpu_backend', 'cpu', CPU_CANDIDATE, ['a', 'b'], [{'text': ''}, {'text': ''}]),
        ):
            with self.subTest(case=label):
                calls = []

                def read_fn(imgs, r=reply):
                    calls.append(tuple(imgs))
                    return list(r)

                item, _ = self._worker(mode, read_fn, cpu_read_fn=read_fn, gpu_candidate=candidate)
                results, _ = item.read_many_with_info(images)
                self.assertEqual(results, reply)
                self.assertEqual(len(calls), 1)


class CatalogOCRLockTests(unittest.TestCase):
    def test_concurrent_read_many_uses_worker_lock_and_health_answers_while_cpu_opens(self):
        gpu_entered = threading.Event()
        gpu_release = threading.Event()
        cpu_entered = threading.Event()
        cpu_release = threading.Event()
        gpu_closes = [0]
        cpu_opens = [0]

        def gpu_read(images):
            gpu_entered.set()
            if not gpu_release.wait(timeout=5.0):
                raise AssertionError('timed out waiting for gpu_release')
            raise BackendUnavailable('dml lost')

        gpu_backend = SimpleNamespace(
            candidate=DML_CANDIDATE,
            fingerprint='gpu-fp',
            read_many=gpu_read,
            close=lambda: gpu_closes.__setitem__(0, gpu_closes[0] + 1),
        )
        cpu_backend = SimpleNamespace(
            candidate=CPU_CANDIDATE,
            fingerprint='cpu-fp',
            read_many=lambda images: [{'text': f'cpu:{img}'} for img in images],
            close=lambda: None,
        )

        def opener(device):
            if device == 'cpu':
                cpu_opens[0] += 1
                cpu_entered.set()
                if not cpu_release.wait(timeout=5.0):
                    raise AssertionError('timed out waiting for cpu_release')
                return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        item = CatalogOCR.__new__(CatalogOCR)
        item.lock = threading.RLock()
        item.failure = None
        item.settings = {'device': 'auto'}
        item.assets = SimpleNamespace(
            model='charspot-small',
            source={'name': 'CharSpot small', 'revision': 'r1', 'license': 'MIT'},
        )
        item.engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='cpu')

        outcomes = [None, None]
        errors = [None, None]
        t2_started = threading.Event()

        def run_first():
            try:
                outcomes[0] = item.read_many_with_info(['a'])
            except BaseException as exc:
                errors[0] = exc

        def run_second():
            try:
                t2_started.set()
                outcomes[1] = item.read_many_with_info(['b'])
            except BaseException as exc:
                errors[1] = exc

        t1 = threading.Thread(target=run_first, daemon=True)
        t2 = threading.Thread(target=run_second, daemon=True)
        t1.start()
        self.assertTrue(gpu_entered.wait(timeout=5.0))
        t2.start()
        self.assertTrue(t2_started.wait(timeout=5.0))
        gpu_release.set()

        self.assertTrue(cpu_entered.wait(timeout=5.0))
        health_during_open = item.health()
        self.assertFalse(health_during_open['ready'])
        cpu_release.set()

        t1.join(timeout=5.0)
        t2.join(timeout=5.0)
        self.assertFalse(t1.is_alive())
        self.assertFalse(t2.is_alive())
        self.assertEqual(errors, [None, None])
        self.assertEqual(gpu_closes[0], 1)
        self.assertEqual(cpu_opens[0], 1)
        self.assertEqual(outcomes[0][0], [{'text': 'cpu:a'}])
        self.assertEqual(outcomes[1][0], [{'text': 'cpu:b'}])
        self.assertEqual(outcomes[0][1]['execution']['device'], 'cpu')
        self.assertEqual(outcomes[1][1]['execution']['device'], 'cpu')
        self.assertTrue(outcomes[0][1]['execution']['gpuLost'])
        self.assertTrue(outcomes[1][1]['execution']['gpuLost'])


if __name__ == '__main__':
    unittest.main()
