"""GPU-loss contracts for NativeCudaOCR and broken-stderr fallback across OCR, detector, and restorer."""
from collections import OrderedDict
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
from ocr_backend import NativeCudaOCR, OnnxOCR
from ocr_device_selection import BackendUnavailable, DeviceCandidate, DeviceEngine
from ocr_graph import CapacityExceeded
import ocr_jobs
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


_VOCAB = ['王', '玉', '　', 'あ']


def _charspot_arrays(text='', *, overflow=False):
    if overflow:
        return (
            np.zeros((4,), dtype=np.int64),
            np.zeros((4,), dtype=np.int64),
            np.zeros((4, 4), dtype=np.float32),
            np.zeros((4,), dtype=np.float32),
            np.array(0, dtype=np.int64),
            np.array(True),
            np.array(0, dtype=np.int64),
        )
    if not text:
        return (
            np.zeros((4,), dtype=np.int64),
            np.zeros((4,), dtype=np.int64),
            np.zeros((4, 4), dtype=np.float32),
            np.zeros((4,), dtype=np.float32),
            np.array(0, dtype=np.int64),
            np.array(False),
            np.array(0, dtype=np.int64),
        )
    ch_id = _VOCAB.index(text)
    return (
        np.array([ch_id, 0, 0, 0], dtype=np.int64),
        np.array([0, 0, 0, 0], dtype=np.int64),
        np.zeros((4, 4), dtype=np.float32),
        np.ones((4,), dtype=np.float32),
        np.array(1, dtype=np.int64),
        np.array(False),
        np.array(1, dtype=np.int64),
    )


def _nar_row(char=''):
    eos = 6817
    row = [eos] * 161
    if char:
        row[0] = _VOCAB.index(char)
    return np.asarray([row], dtype=np.int64)


class _Session:
    def __init__(self, replies):
        self._replies = list(replies)
        self.calls = []

    def run(self, _names, inputs):
        self.calls.append(tuple(inputs['img'].shape) if 'img' in inputs else tuple(inputs['P'].shape))
        reply = self._replies.pop(0)
        if isinstance(reply, Exception):
            raise reply
        return reply


class OnnxOCRSilentSessionTests(unittest.TestCase):
    def _charspot(self, sessions, *, backend_name='directml'):
        backend = OnnxOCR.__new__(OnnxOCR)
        backend.candidate = DML_CANDIDATE if backend_name == 'directml' else CPU_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.profiling = False
        backend.cache_size = 4
        backend.sessions = OrderedDict(sessions)
        backend.builds = []
        backend.profiles = []
        backend.runtime_errors = ()
        backend.assets = SimpleNamespace(
            model='charspot-small',
            vocab=_VOCAB,
            manifest={'candidateCapacity': 4, 'characterCapacity': 4},
            core=SimpleNamespace(
                preprocess=lambda img: (np.zeros((3, img.height, img.width), dtype=np.float32), (1.0, 1.0)),
                result=lambda selected, ids, boxes, scores, factors, vocab: {
                    'text': ''.join(vocab[int(ids[i])] for i in selected),
                    'chars': [],
                },
            ),
        )
        return backend

    def _nar(self, session, *, backend_name='directml'):
        eos = 6817
        backend = OnnxOCR.__new__(OnnxOCR)
        backend.candidate = DML_CANDIDATE if backend_name == 'directml' else CPU_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.profiling = False
        backend.cache_size = 4
        backend.sessions = OrderedDict({None: session})
        backend.builds = []
        backend.profiles = []
        backend.runtime_errors = ()
        backend.assets = SimpleNamespace(
            model='nar-r16',
            vocab=SimpleNamespace(
                eos=eos,
                decode=lambda ids: [
                    ''.join(_VOCAB[int(i)] for i in row[:list(row).index(eos)] if int(i) < len(_VOCAB))
                    for row in ids
                ],
            ),
            preprocess=SimpleNamespace(
                empty_inputs=lambda n: {
                    'P': np.zeros((n, 2), dtype=np.float32),
                    'V': np.zeros((n, 2), dtype=np.bool_),
                    'R': np.zeros((n, 2), dtype=np.int64),
                    'C': np.zeros((n, 2), dtype=np.int64),
                },
                preprocess=lambda image, inputs: None,
            ),
        )
        return backend

    def test_charspot_checks_only_the_silent_canvas_session_and_accepts_expected_reading(self):
        square_crop = Image.new('RGB', (64, 64), 'white')
        tall_crop = Image.new('RGB', (16, 64), 'white')
        square_session = _Session([_charspot_arrays('あ')])
        tall_session = _Session([_charspot_arrays(''), _charspot_arrays('王')])
        backend = self._charspot({(256, 512): square_session, (512, 256): tall_session})

        results = backend.read_many([square_crop, tall_crop])
        self.assertEqual([r['text'] for r in results], ['あ', ''])
        self.assertEqual(len(square_session.calls), 1)
        self.assertEqual(len(tall_session.calls), 2)
        self.assertEqual(tall_session.calls[1], (1, 4, 512, 256))

    def test_charspot_fails_when_tall_silent_session_is_broken_even_if_square_session_is_healthy(self):
        square_crop = Image.new('RGB', (64, 64), 'white')
        tall_crop = Image.new('RGB', (16, 64), 'white')
        square_session = _Session([_charspot_arrays('あ'), _charspot_arrays('王')])
        tall_session = _Session([_charspot_arrays(''), _charspot_arrays('玉')])
        backend = self._charspot({(256, 512): square_session, (512, 256): tall_session})

        with self.assertRaises(BackendUnavailable):
            backend.read_many([square_crop, tall_crop])
        self.assertEqual(len(square_session.calls), 1)
        self.assertEqual(len(tall_session.calls), 2)

    def test_nar_checks_none_session_when_all_readings_lack_readable_text(self):
        crop = Image.new('RGB', (32, 64), 'white')
        ok_session = _Session([[_nar_row('')], [_nar_row('王')]])
        ok_backend = self._nar(ok_session)
        self.assertEqual([r['text'] for r in ok_backend.read_many([crop])], [''])
        self.assertEqual(len(ok_session.calls), 2)

        bad_session = _Session([[_nar_row('')], [_nar_row('玉')]])
        bad_backend = self._nar(bad_session)
        with self.assertRaises(BackendUnavailable):
            bad_backend.read_many([crop])
        self.assertEqual(len(bad_session.calls), 2)

    def test_nar_with_readable_text_empty_batch_and_cpu_never_do_extra_run(self):
        crop = Image.new('RGB', (32, 64), 'white')
        dml_text_session = _Session([[_nar_row('あ')]])
        self.assertEqual(self._nar(dml_text_session).read_many([crop])[0]['text'], 'あ')
        self.assertEqual(len(dml_text_session.calls), 1)

        dml_empty_session = _Session([])
        self.assertEqual(self._nar(dml_empty_session).read_many([]), [])
        self.assertEqual(len(dml_empty_session.calls), 0)

        cpu_nar_session = _Session([[_nar_row('')]])
        self.assertEqual(self._nar(cpu_nar_session, backend_name='cpu').read_many([crop])[0]['text'], '')
        self.assertEqual(len(cpu_nar_session.calls), 1)

        cpu_charspot_session = _Session([(
            np.zeros((4, 4), dtype=np.float32),
            np.ones((4,), dtype=np.float32),
            np.zeros((4,), dtype=np.int64),
            np.zeros((0,), dtype=np.int64),
        )])
        self.assertEqual(self._charspot({None: cpu_charspot_session}, backend_name='cpu').read_many([crop])[0]['text'], '')
        self.assertEqual(len(cpu_charspot_session.calls), 1)

    def test_fullwidth_space_is_not_readable_and_triggers_test_picture(self):
        self.assertFalse(ocr_jobs.readable('　'))
        self.assertTrue(ocr_jobs.readable('王'))
        crop = Image.new('RGB', (64, 64), 'white')

        ok_session = _Session([_charspot_arrays('　'), _charspot_arrays('王')])
        ok_backend = self._charspot({(256, 512): ok_session})
        self.assertEqual(ok_backend.read_many([crop])[0]['text'], '　')
        self.assertEqual(len(ok_session.calls), 2)

        bad_session = _Session([_charspot_arrays('　'), _charspot_arrays('玉')])
        bad_backend = self._charspot({(256, 512): bad_session})
        with self.assertRaises(BackendUnavailable):
            bad_backend.read_many([crop])
        self.assertEqual(len(bad_session.calls), 2)

    def test_capacity_exceeded_on_test_picture_leaves_read_many_as_capacity_exceeded(self):
        crop = Image.new('RGB', (64, 64), 'white')
        session = _Session([_charspot_arrays(''), _charspot_arrays(overflow=True)])
        backend = self._charspot({(256, 512): session})
        with self.assertRaises(CapacityExceeded) as ctx:
            backend.read_many([crop])
        self.assertIs(type(ctx.exception), CapacityExceeded)


class NativeCudaOCRSilentTests(unittest.TestCase):
    def test_non_empty_silent_batch_checks_test_picture_and_rejects_wrong_text(self):
        crop = Image.new('RGB', (16, 16), 'white')

        ok_calls = []
        ok_backend = _native_cuda_ocr(
            'charspot-small',
            obj=SimpleNamespace(read_many=lambda imgs: (ok_calls.append([i.size for i in imgs]) or [{'text': '王' if len(ok_calls) == 2 else '　'} for _ in imgs])),
        )
        self.assertEqual(ok_backend.read_many([crop]), [{'text': '　'}])
        self.assertEqual(ok_calls, [[(16, 16)], [(64, 64)]])

        bad_calls = []
        bad_backend = _native_cuda_ocr(
            'charspot-small',
            obj=SimpleNamespace(read_many=lambda imgs: (bad_calls.append([i.size for i in imgs]) or [{'text': '玉' if len(bad_calls) == 2 else ''} for _ in imgs])),
        )
        with self.assertRaises(BackendUnavailable):
            bad_backend.read_many([crop])
        self.assertEqual(bad_calls, [[(16, 16)], [(64, 64)]])

    def test_nar_silent_batch_checks_test_picture(self):
        crop = Image.new('RGB', (16, 16), 'white')
        eos = 6817
        calls = []

        def fake_ids(images):
            calls.append(len(images))
            row = [eos] * 161
            if len(calls) == 2:
                row[0] = 1
            return np.asarray([row], dtype=np.int64)

        vocab = SimpleNamespace(eos=eos, decode=lambda ids: ['王' if row[0] == 1 else '' for row in ids])
        backend = NativeCudaOCR.__new__(NativeCudaOCR)
        backend.candidate = CUDA_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.api = SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
        backend.assets = SimpleNamespace(model='nar-r16', vocab=vocab)
        backend.obj = SimpleNamespace(ids=fake_ids)

        self.assertEqual(backend.read_many([crop])[0]['text'], '')
        self.assertEqual(calls, [1, 1])

    def test_batch_with_text_or_empty_batch_makes_no_extra_run(self):
        crop = Image.new('RGB', (16, 16), 'white')
        calls = []
        backend = _native_cuda_ocr(
            'charspot-small',
            obj=SimpleNamespace(read_many=lambda imgs: (calls.append(len(imgs)) or [{'text': 'あ'} for _ in imgs])),
        )
        self.assertEqual(backend.read_many([crop]), [{'text': 'あ'}])
        self.assertEqual(calls, [1])
        self.assertEqual(backend.read_many([]), [])
        self.assertEqual(calls, [1])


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
