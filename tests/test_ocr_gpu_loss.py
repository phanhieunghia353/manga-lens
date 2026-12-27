"""GPU-loss contracts for NativeCudaOCR and broken-stderr fallback across OCR, detector, and restorer."""
from collections import OrderedDict
import contextlib
import gc
import importlib
import io
import json
from pathlib import Path
import sys
import tempfile
import threading
import types
from types import SimpleNamespace
import unittest
from unittest import mock
import weakref

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'reader'))

import detector_catalog
from detector_catalog import PPBackend, PPDetector
from ocr_backend import NativeCudaOCR, OnnxOCR
from ocr_device_selection import (
    BackendSelectionError,
    BackendUnavailable,
    DeviceCandidate,
    DeviceEngine,
    select_backend,
)
from ocr_graph import CapacityExceeded, bucket_shape
import ocr_backend
import ocr_catalog
import ocr_jobs
import ocr_runtime
from ocr_runtime import CatalogOCR
from restorer import Restorer
from seeing_fakes import (
    BROKEN, EOS, VOCAB, CharSpotSession, CudaCharSpot, CudaNar, NarPreprocess, NarSession,
    black_square, charspot_preprocess, nar_text, see,
)


CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
DML_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
CUDA_CANDIDATE = DeviceCandidate('cuda-native', 0, 'nvidia', 'GPU', 'cuda:0')

ORT_ERROR_NAMES = (
    'Fail',
    'InvalidArgument',
    'InvalidGraph',
    'NotImplemented',
    'RuntimeException',
    'EPFail',
)


def _fake_ort_modules():
    errors = {name: type(name, (Exception,), {}) for name in ORT_ERROR_NAMES}
    ort_mod = types.ModuleType('onnxruntime')
    capi_mod = types.ModuleType('onnxruntime.capi')
    state_mod = types.ModuleType('onnxruntime.capi.onnxruntime_pybind11_state')
    for name, cls in errors.items():
        setattr(state_mod, name, cls)
    ort_mod.capi = capi_mod
    capi_mod.onnxruntime_pybind11_state = state_mod
    modules = {
        'onnxruntime': ort_mod,
        'onnxruntime.capi': capi_mod,
        'onnxruntime.capi.onnxruntime_pybind11_state': state_mod,
    }
    return modules, errors


class _FakeSessionOptions:
    def __init__(self):
        self.config_entries = {}
        self.free_dim_overrides = {}
        self.enable_profiling = False
        self.profile_file_prefix = None

    def add_session_config_entry(self, key, value):
        self.config_entries[key] = value

    def add_free_dimension_override_by_name(self, name, value):
        self.free_dim_overrides[name] = value


class _FakeOrt:
    __version__ = '1.24.4'
    ExecutionMode = SimpleNamespace(ORT_SEQUENTIAL=0)
    GraphOptimizationLevel = SimpleNamespace(ORT_ENABLE_ALL=99)

    def __init__(self, available_providers, make_session):
        self._available = list(available_providers)
        self._make_session = make_session

    def get_available_providers(self):
        return list(self._available)

    def SessionOptions(self):
        return _FakeSessionOptions()

    def InferenceSession(self, source, sess_options=None, providers=None):
        names = [p[0] if isinstance(p, tuple) else p for p in (providers or [])]
        primary = names[0]
        inner = self._make_session(primary, sess_options)

        def end_profiling():
            path = Path(f'{sess_options.profile_file_prefix}.json')
            events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': primary}}]
            path.write_text(json.dumps(events), encoding='utf-8')
            return str(path)

        return SimpleNamespace(
            run=inner.run,
            get_providers=lambda: [n for n in names if n in self._available],
            disable_fallback=lambda: None,
            end_profiling=end_profiling,
        )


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

    def test_cuda_device_one_synchronizes_only_device_one(self):
        candidate = DeviceCandidate('cuda-native', 1, 'nvidia', 'GPU 1', 'cuda:1')
        white = Image.new('RGB', (16, 16), 'white')

        for model in ('charspot-small', 'nar-r16'):
            with self.subTest(model=model), tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp).resolve()
                pkg = f'_fake_cuda_pkg_{model.replace("-", "_")}'
                backends_dir = folder / pkg / 'backends'
                backends_dir.mkdir(parents=True)
                (folder / pkg / '__init__.py').write_text('', encoding='utf-8')
                (backends_dir / '__init__.py').write_text('', encoding='utf-8')
                (backends_dir / 'cuda.py').write_text('CudaBackend = None\n', encoding='utf-8')

                torch_sync_calls = []
                api_sync_calls = []
                backend_devices = []
                name_queries = []

                fake_torch = SimpleNamespace(
                    __version__='2.5.0',
                    version=SimpleNamespace(cuda='12.4', hip=None),
                    cuda=SimpleNamespace(
                        is_available=lambda: True,
                        get_device_name=lambda index: (name_queries.append(index) or f'Fake GPU {index}'),
                        synchronize=lambda *args: torch_sync_calls.append(args),
                    ),
                    inference_mode=contextlib.nullcontext,
                )

                def make_cuda_backend(_folder, **kwargs):
                    dev = kwargs['device']
                    backend_devices.append(dev)
                    net = SimpleNamespace(parameters=lambda d=dev: [SimpleNamespace(device=d)])
                    if model == 'charspot-small':
                        reader = CudaCharSpot()
                        reader.dense = net
                        reader.tail = net
                    else:
                        reader = CudaNar()
                        reader.net = net
                    return reader

                real_native_backend = ocr_catalog.native_backend

                def spy_native_backend(assets, index):
                    obj, real_api, metadata = real_native_backend(assets, index)

                    class _SpyApi:
                        device = real_api.device

                        def synchronize(self, *args):
                            api_sync_calls.append(args)
                            return real_api.synchronize(*args)

                    return obj, _SpyApi(), metadata

                assets = SimpleNamespace(
                    model=model,
                    folder=folder,
                    package=pkg,
                    source={'revision': 'r1'},
                    vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                )

                with (
                    mock.patch.dict(sys.modules, {'torch': fake_torch}),
                    mock.patch.object(sys, 'path', [str(folder), *sys.path]),
                    mock.patch.object(ocr_catalog, 'native_backend', spy_native_backend),
                ):
                    importlib.invalidate_caches()
                    mod = importlib.import_module(pkg + '.backends.cuda')
                    mod.CudaBackend = make_cuda_backend

                    backend = NativeCudaOCR(assets, candidate)
                    backend.preflight()
                    readable_res = backend.read_many([black_square((16, 16))])
                    silent_res = backend.read_many([white])

                self.assertEqual(name_queries, [1])
                self.assertEqual(backend_devices, ['cuda:1'])
                self.assertEqual(backend.api.device, 'cuda:1')
                self.assertEqual([r['text'] for r in readable_res], ['あ'])
                self.assertEqual([r['text'] for r in silent_res], [''])
                self.assertEqual(api_sync_calls, [('cuda:1',)] * 4)
                self.assertEqual(torch_sync_calls, [('cuda:1',)] * 4)

    def test_charspot_cuda_preflight_requires_all_dense_and_tail_params_on_chosen_device(self):
        candidate = DeviceCandidate('cuda-native', 1, 'nvidia', 'GPU 1', 'cuda:1')

        def make_backend(dense_devices, tail_devices):
            reader = CudaCharSpot()
            reader.dense = SimpleNamespace(
                parameters=lambda ds=dense_devices: [SimpleNamespace(device=d) for d in ds]
            )
            reader.tail = SimpleNamespace(
                parameters=lambda ds=tail_devices: [SimpleNamespace(device=d) for d in ds]
            )
            backend = NativeCudaOCR.__new__(NativeCudaOCR)
            backend.candidate = candidate
            backend.lock = threading.RLock()
            backend.closed = False
            backend.api = SimpleNamespace(device='cuda:1', synchronize=lambda device: None)
            backend.assets = SimpleNamespace(model='charspot-small')
            backend.metadata = {'device': 'cuda:1'}
            backend.obj = reader
            return backend, reader

        good_backend, good_reader = make_backend(('cuda:1', 'cuda:1'), ('cuda:1', 'cuda:1'))
        good_backend.preflight()
        self.assertEqual(good_reader.seen, [['王']])
        self.assertEqual(len(good_backend.fingerprint), 64)

        bad_cases = (
            ('dense_on_cpu', ('cpu',), ('cuda:1',)),
            ('tail_on_cpu', ('cuda:1',), ('cpu',)),
            ('dense_mixed_with_cpu', ('cuda:1', 'cpu'), ('cuda:1',)),
            ('tail_mixed_with_cpu', ('cuda:1',), ('cuda:1', 'cpu')),
            ('both_on_other_cuda_device', ('cuda:0',), ('cuda:0',)),
        )
        for label, dense_devices, tail_devices in bad_cases:
            with self.subTest(case=label):
                bad_backend, bad_reader = make_backend(dense_devices, tail_devices)
                with self.assertRaises(BackendUnavailable):
                    bad_backend.preflight()
                self.assertEqual(bad_reader.seen, [['王']])
                self.assertFalse(hasattr(bad_backend, 'fingerprint'))

    def test_charspot_cuda_refuses_more_or_fewer_readings_than_crops(self):
        class _WrongCountCudaCharSpot(CudaCharSpot):
            def __init__(self, delta):
                super().__init__()
                self._delta = delta

            def read_many(self, images):
                readings = super().read_many(images)
                if self._delta < 0:
                    return readings[:len(readings) + self._delta]
                if self._delta > 0:
                    return readings + [readings[-1]] * self._delta
                return readings

        one_crop = [black_square((16, 16))]
        two_crops = [black_square((16, 16)), ocr_backend.test_picture()]

        exact = _WrongCountCudaCharSpot(0)
        self.assertEqual(
            _native_cuda_ocr('charspot-small', obj=exact).read_many(two_crops),
            [{'text': 'あ'}, {'text': '王'}],
        )
        self.assertEqual(exact.seen, [['あ', '王']])

        for delta in (-1, 1):
            for crops, expected_seen in ((one_crop, [['あ']]), (two_crops, [['あ', '王']])):
                with self.subTest(delta=delta, crops=len(crops)):
                    reader = _WrongCountCudaCharSpot(delta)
                    backend = _native_cuda_ocr('charspot-small', obj=reader)
                    with self.assertRaises(BackendUnavailable):
                        backend.read_many(crops)
                    self.assertEqual(reader.seen, expected_seen)

    def test_cuda_weight_load_failure_uses_next_device_in_auto_and_refuses_explicit_gpu(self):
        modules, _ = _fake_ort_modules()
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }
        errors = (
            ('oom', RuntimeError('CUDA out of memory')),
            ('import', ImportError('cannot load cuda weights module')),
        )

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(sys.modules, modules):
            folder = Path(tmp)
            graph = folder / 'nar.onnx'
            graph.write_bytes(b'nar-graph')
            assets = SimpleNamespace(
                model='nar-r16',
                folder=folder,
                graph=graph,
                source={'revision': 'r1'},
                runtime_lock_sha='lock-sha',
                vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                preprocess=NarPreprocess,
            )

            for label, load_error in errors:
                def failing_native(_assets, _index, err=load_error):
                    raise err

                with mock.patch.object(ocr_catalog, 'native_backend', failing_native):
                    with self.subTest(error=label, next_device='directml'):
                        opened = []
                        ort = _FakeOrt(
                            ['DmlExecutionProvider', 'CPUExecutionProvider'],
                            lambda provider, _opts: (opened.append(provider) or NarSession()),
                        )
                        hw = {
                            'adapters': [dml_adapter],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        backend, selection = ocr_backend.open_ocr(
                            assets, 'auto', ort, folder / f'dml-{label}', hardware=hw
                        )
                        try:
                            self.assertEqual(backend.candidate.backend, 'directml')
                            self.assertEqual(selection['execution']['device'], 'gpu')
                            self.assertEqual(selection['execution']['backend'], 'directml')
                            self.assertFalse(selection['fallbackToCPU'])
                            self.assertEqual([f['backend'] for f in selection['fallbacks']], ['cuda-native'])
                            self.assertEqual(backend.read_many([black_square()])[0]['text'], 'あ')
                            self.assertEqual(opened, ['DmlExecutionProvider', 'DmlExecutionProvider'])
                        finally:
                            backend.close()

                    with self.subTest(error=label, next_device='cpu'):
                        opened = []
                        ort = _FakeOrt(
                            ['CPUExecutionProvider'],
                            lambda provider, _opts: (opened.append(provider) or NarSession()),
                        )
                        hw = {
                            'adapters': [],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        backend, selection = ocr_backend.open_ocr(
                            assets, 'auto', ort, folder / f'cpu-{label}', hardware=hw
                        )
                        try:
                            self.assertEqual(backend.candidate.backend, 'cpu')
                            self.assertEqual(selection['execution']['device'], 'cpu')
                            self.assertTrue(selection['fallbackToCPU'])
                            self.assertEqual([f['backend'] for f in selection['fallbacks']], ['cuda-native'])
                            self.assertEqual(backend.read_many([black_square()])[0]['text'], 'あ')
                            self.assertEqual(opened, ['CPUExecutionProvider', 'CPUExecutionProvider'])
                        finally:
                            backend.close()

                        opened_gpu = []
                        ort_gpu = _FakeOrt(
                            ['CPUExecutionProvider'],
                            lambda provider, _opts: (opened_gpu.append(provider) or NarSession()),
                        )
                        with self.assertRaises(BackendSelectionError) as ctx:
                            ocr_backend.open_ocr(assets, 'gpu', ort_gpu, folder / f'gpu-{label}', hardware=hw)
                        self.assertEqual([a['backend'] for a in ctx.exception.attempts], ['cuda-native'])
                        self.assertEqual(opened_gpu, [])

    def test_closed_cuda_reader_releases_model_without_gc(self):
        fake_torch = SimpleNamespace(inference_mode=contextlib.nullcontext)
        for model in ('charspot-small', 'nar-r16'):
            with self.subTest(model=model):
                model_refs = []

                def fake_native_backend(assets, index):
                    model_obj = CudaCharSpot() if assets.model == 'charspot-small' else CudaNar()
                    model_refs.append(weakref.ref(model_obj))
                    api = SimpleNamespace(device=f'cuda:{index}', synchronize=lambda _dev: None)
                    return model_obj, api, {'device': f'cuda:{index}'}

                assets = SimpleNamespace(
                    model=model,
                    vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                )

                was_gc_enabled = gc.isenabled()
                gc.disable()
                try:
                    with (
                        mock.patch.dict(sys.modules, {'torch': fake_torch}),
                        mock.patch.object(ocr_catalog, 'native_backend', fake_native_backend),
                    ):
                        backend = NativeCudaOCR(assets, CUDA_CANDIDATE)
                        self.assertEqual(len(model_refs), 1)
                        self.assertIsNotNone(model_refs[0]())
                        self.assertEqual(backend.read_many([black_square()])[0]['text'], 'あ')
                        self.assertIsNotNone(model_refs[0]())

                        backend.close()
                        self.assertIsNone(model_refs[0]())
                        with self.assertRaises(RuntimeError) as ctx:
                            backend.read_many([black_square()])
                        self.assertIs(type(ctx.exception), RuntimeError)
                finally:
                    if was_gc_enabled:
                        gc.enable()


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

            def confirm(self):
                pass  # Nothing here paints black.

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


CANVASES = (
    (256, 512), (512, 256), (128, 1024), (1024, 128), (64, 2048), (2048, 64), (32, 4096), (4096, 32),
)


class _CpuSession:
    def __init__(self, reply):
        self._reply = reply
        self.calls = []

    def run(self, _names, inputs):
        self.calls.append(tuple(inputs['img'].shape))
        return self._reply


def _crop_size_for_canvas(canvas):
    ch, cw = canvas
    for div in (2, 4, 1):
        h, w = ch // div, cw // div
        if h >= 16 and w >= 16 and h % 16 == 0 and w % 16 == 0 and h * w <= 256 * 16 * 16:
            if bucket_shape(h, w) == canvas:
                return w, h
    raise AssertionError(f'No valid crop size found for canvas {canvas}')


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
        backend.assets = SimpleNamespace(
            model='charspot-small',
            vocab=VOCAB,
            manifest={'candidateCapacity': 4, 'characterCapacity': 4},
            core=SimpleNamespace(
                preprocess=charspot_preprocess,
                result=lambda selected, ids, boxes, scores, factors, vocab: {
                    'text': ''.join(vocab[int(ids[i])] for i in selected),
                    'chars': [],
                },
            ),
        )
        return backend

    def _nar(self, session, *, backend_name='directml'):
        backend = OnnxOCR.__new__(OnnxOCR)
        backend.candidate = DML_CANDIDATE if backend_name == 'directml' else CPU_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.profiling = False
        backend.cache_size = 4
        backend.sessions = OrderedDict({None: session})
        backend.builds = []
        backend.profiles = []
        backend.assets = SimpleNamespace(
            model='nar-r16',
            vocab=SimpleNamespace(eos=EOS, decode=nar_text),
            preprocess=NarPreprocess,
        )
        return backend

    def test_charspot_checks_test_picture_on_every_silent_shape(self):
        square = CharSpotSession()
        tall = CharSpotSession()
        backend = self._charspot({(256, 512): square, (512, 256): tall})
        read = backend.read_many([black_square(), Image.new('RGB', (16, 64), 'white')])
        self.assertEqual([r['text'] for r in read], ['あ', ''])
        self.assertEqual(square.seen, [['あ']])  # It gave text: not asked again.
        self.assertEqual(tall.seen, [[''], ['王']])
        self.assertEqual(tall.shapes, [(1, 4, 512, 256)] * 2)

    def test_charspot_fails_when_tall_session_is_broken_even_if_square_session_is_healthy(self):
        for mode in BROKEN:
            with self.subTest(mode=mode):
                square, tall = CharSpotSession(), CharSpotSession(mode)
                backend = self._charspot({(256, 512): square, (512, 256): tall})
                with self.assertRaises(BackendUnavailable):
                    backend.read_many([black_square(), Image.new('RGB', (16, 64), 'white')])
                self.assertEqual(square.seen, [['あ']])
                self.assertEqual(tall.seen, [[''], ['王']])
                self.assertEqual(tall.shapes, [(1, 4, 512, 256)] * 2)

    def test_every_canvas_of_charspot_is_checked_with_the_test_picture(self):
        for canvas in CANVASES:
            for mode in ('healthy', *BROKEN):
                with self.subTest(canvas=canvas, mode=mode):
                    session = CharSpotSession(mode)
                    backend = self._charspot({canvas: session})
                    crop = Image.new('RGB', _crop_size_for_canvas(canvas), 'white')
                    if mode == 'healthy':
                        self.assertEqual([r['text'] for r in backend.read_many([crop])], [''])
                    else:
                        with self.assertRaises(BackendUnavailable):
                            backend.read_many([crop])
                    self.assertEqual(session.seen, [[''], ['王']])
                    self.assertEqual(session.shapes, [(1, 4, *canvas)] * 2)
                    self.assertEqual(list(backend.sessions), [canvas])

    def test_nar_checks_the_test_picture_when_no_reading_has_text(self):
        crop = Image.new('RGB', (32, 64), 'white')
        session = NarSession()
        self.assertEqual([r['text'] for r in self._nar(session).read_many([crop])], [''])
        self.assertEqual(session.seen, [[''], ['王']])
        for mode in BROKEN:
            with self.subTest(mode=mode):
                session = NarSession(mode)
                with self.assertRaises(BackendUnavailable):
                    self._nar(session).read_many([crop])
                self.assertEqual(session.seen, [[''], ['王']])

    def test_nar_with_readable_text_empty_batch_and_cpu_never_do_extra_run(self):
        white = Image.new('RGB', (32, 64), 'white')
        session = NarSession()
        self.assertEqual(self._nar(session).read_many([black_square((32, 64))])[0]['text'], 'あ')
        self.assertEqual(session.seen, [['あ']])

        session = NarSession()
        self.assertEqual(self._nar(session).read_many([]), [])
        self.assertEqual(session.seen, [])

        session = NarSession()
        self.assertEqual(self._nar(session, backend_name='cpu').read_many([white])[0]['text'], '')
        self.assertEqual(session.seen, [['']])

        cpu_charspot_session = _CpuSession((
            np.zeros((4, 4), dtype=np.float32),
            np.ones((4,), dtype=np.float32),
            np.zeros((4,), dtype=np.int64),
            np.zeros((0,), dtype=np.int64),
        ))
        self.assertEqual(self._charspot({None: cpu_charspot_session}, backend_name='cpu').read_many([white])[0]['text'], '')
        self.assertEqual(len(cpu_charspot_session.calls), 1)

    def test_fullwidth_space_is_not_readable_and_triggers_test_picture(self):
        self.assertFalse(ocr_jobs.readable('　'))
        self.assertTrue(ocr_jobs.readable('王'))
        crop = Image.new('RGB', (64, 64), 'white')
        session = CharSpotSession(blank='　')
        self.assertEqual(self._charspot({(256, 512): session}).read_many([crop])[0]['text'], '　')
        self.assertEqual(session.seen, [[''], ['王']])
        for mode in BROKEN:
            with self.subTest(mode=mode):
                session = CharSpotSession(mode, blank='　')
                with self.assertRaises(BackendUnavailable):
                    self._charspot({(256, 512): session}).read_many([crop])
                self.assertEqual(session.seen, [[''], ['王']])

    def test_capacity_exceeded_on_test_picture_leaves_read_many_as_capacity_exceeded(self):
        session = CharSpotSession('overflow')
        with self.assertRaises(CapacityExceeded) as ctx:
            self._charspot({(256, 512): session}).read_many([Image.new('RGB', (64, 64), 'white')])
        self.assertIs(type(ctx.exception), CapacityExceeded)
        self.assertEqual(session.seen, [[''], ['王']])


    def test_gpu_that_fails_in_the_middle_of_a_page_leaves_nothing_of_its_own(self):
        """Every crop is read again on the CPU, in order: no answer missing, doubled or swapped."""
        star = Image.new('RGB', (64, 64), 'white')
        star.paste('black', (0, 0, 20, 5))
        star.paste('black', (40, 30, 64, 64))
        crops = [black_square(), ocr_backend.test_picture(), star, Image.new('RGB', (64, 64), 'white'), black_square()]
        gpu_session, cpu_session = NarSession('wrong'), NarSession()
        answer = gpu_session.run

        def dies_at_the_third(names, inputs):
            if len(gpu_session.seen) == 2:
                raise RuntimeError('device removed')
            return answer(names, inputs)

        gpu_session.run = dies_at_the_third
        gpu, cpu = self._nar(gpu_session), self._nar(cpu_session, backend_name='cpu')
        gpu.fingerprint, cpu.fingerprint = 'gpu', 'cpu'
        worker = CatalogOCR.__new__(CatalogOCR)
        worker.lock, worker.failure, worker.settings = threading.RLock(), None, {'device': 'auto'}
        worker.assets = SimpleNamespace(model='nar-r16', source={'name': 'NAR', 'revision': 'r1', 'license': 'x'})
        worker.engine = DeviceEngine('OCR', 'auto', lambda device: (cpu if device == 'cpu' else gpu, {'fallbacks': [], 'fallbackReason': None}))

        read, info = worker.read_many_with_info(crops)
        self.assertEqual([result['text'] for result in read], ['あ', '王', '玉', '', 'あ'])
        self.assertEqual(gpu_session.seen, [['あ'], ['王']])
        self.assertEqual(len(cpu_session.seen), 5)
        self.assertEqual((info['execution']['device'], info['execution']['gpuLost']), ('cpu', True))

    def test_charspot_full_cache_frees_evicted_session_before_creating_new_one(self):
        backend = self._charspot({})
        backend.cache_size = 2
        backend.ort = SimpleNamespace()
        backend.output = Path('.')
        backend.threads = 4
        backend.assets.folder = Path('.')
        backend.assets.graph = Path('charspot.onnx')

        created = []
        evicted_alive_at_create = []
        kept_alive_at_create = []

        def fake_create_session(
            ort, model, backend_name, prefix, *, device_id=0, threads=4, allow_cpu_nodes=True, shape_overrides=None
        ):
            shape = (shape_overrides['height'], shape_overrides['width'])
            if len(created) == 2:
                evicted_alive_at_create.append(created[0][1]() is not None)
                kept_alive_at_create.append(created[1][1]() is not None)
            session = CharSpotSession()
            created.append((shape, weakref.ref(session)))
            return session

        canvases = ((256, 512), (512, 256), (128, 1024))
        crops = [black_square(_crop_size_for_canvas(canvas)) for canvas in canvases]

        was_gc_enabled = gc.isenabled()
        gc.disable()
        try:
            with mock.patch.object(ocr_backend, 'create_session', fake_create_session):
                results = backend.read_many(crops)

            self.assertEqual([r['text'] for r in results], ['あ', 'あ', 'あ'])
            self.assertEqual([shape for shape, _ in created], list(canvases))
            self.assertEqual(evicted_alive_at_create, [False])
            self.assertEqual(kept_alive_at_create, [True])
            self.assertEqual(list(backend.sessions), [(512, 256), (128, 1024)])
            self.assertIsNone(created[0][1]())
            self.assertIsNotNone(created[1][1]())
            self.assertIsNotNone(created[2][1]())
        finally:
            if was_gc_enabled:
                gc.enable()

    def test_nar_single_out_of_range_id_among_good_ids_is_refused_on_gpu(self):
        picture = ocr_backend.test_picture()

        class _CorruptedNarSession(NarSession):
            def __init__(self, position=None, bad_id=None):
                super().__init__()
                self._position = position
                self._bad_id = bad_id

            def run(self, names, inputs):
                [ids] = super().run(names, inputs)
                if self._position is not None:
                    ids[0, self._position] = self._bad_id
                return [ids]

        class _CorruptedCudaNar(CudaNar):
            def __init__(self, position=None, bad_id=None):
                super().__init__()
                self._position = position
                self._bad_id = bad_id

            def ids(self, arrays):
                ids = super().ids(arrays)
                if self._position is not None:
                    ids[0, self._position] = self._bad_id
                return ids

        def make_cuda_nar(reader):
            backend = NativeCudaOCR.__new__(NativeCudaOCR)
            backend.candidate = CUDA_CANDIDATE
            backend.lock = threading.RLock()
            backend.closed = False
            backend.api = SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
            backend.assets = SimpleNamespace(model='nar-r16', vocab=SimpleNamespace(eos=EOS, decode=nar_text))
            backend.obj = reader
            return backend

        dml_ok = _CorruptedNarSession()
        self.assertEqual(self._nar(dml_ok).read_many([picture])[0]['text'], '王')
        self.assertEqual(dml_ok.seen, [['王']])

        cuda_ok = _CorruptedCudaNar()
        self.assertEqual(make_cuda_nar(cuda_ok).read_many([picture])[0]['text'], '王')
        self.assertEqual(cuda_ok.seen, [['王']])

        for gpu_kind in ('directml', 'cuda-native'):
            for position in (0, 80):
                for bad_id in (-1, 6818):
                    with self.subTest(backend=gpu_kind, position=position, bad_id=bad_id):
                        if gpu_kind == 'directml':
                            reader = _CorruptedNarSession(position, bad_id)
                            backend = self._nar(reader)
                        else:
                            reader = _CorruptedCudaNar(position, bad_id)
                            backend = make_cuda_nar(reader)
                        with self.assertRaises(BackendUnavailable):
                            backend.read_many([picture])
                        self.assertEqual(reader.seen, [['王']])

    def test_each_ort_gpu_error_class_falls_back_to_cpu_on_open_and_run(self):
        modules, ort_errors = _fake_ort_modules()
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']
        crop = black_square((32, 64))
        test_page_img = detector_catalog.test_page()
        test_page_pixels = np.asarray(test_page_img.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
        other_page = black_square((256, 256))
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        other_box = np.asarray([[[64, 64], [192, 64], [192, 192], [64, 192]]], dtype=np.float32)

        class _CpuCharSpotSession:
            def run(self, _names, inputs):
                text = see(inputs['img'][0].transpose(1, 2, 0))
                count = len(text)
                ids = np.array([VOCAB.index(ch) for ch in text], dtype=np.int64)
                order = np.arange(count, dtype=np.int64)
                return (
                    np.zeros((count, 4), dtype=np.float32),
                    np.ones((count,), dtype=np.float32),
                    ids,
                    order,
                )

        class _FailingRunCharSpotSession(CharSpotSession):
            def __init__(self, err_cls):
                super().__init__()
                self._err_cls = err_cls

            def run(self, names, inputs):
                padded = inputs['img']
                rows, columns = np.where(padded[0, 3] == 1)
                shown = see(padded[0, :3, :rows.max() + 1, :columns.max() + 1].transpose(1, 2, 0))
                if shown != '王':
                    raise self._err_cls('directml charspot run failed')
                return super().run(names, inputs)

        class _FailingRunNarSession(NarSession):
            def __init__(self, err_cls):
                super().__init__()
                self._err_cls = err_cls

            def run(self, names, inputs):
                pictures = [
                    pixels[:used.any(1).sum(), :used.any(0).sum()]
                    for pixels, used in zip(inputs['P'], inputs['V'])
                ]
                if any(see(pic) != '王' for pic in pictures):
                    raise self._err_cls('directml nar run failed')
                return super().run(names, inputs)

        class _FailingRunPPSession:
            def __init__(self, err_cls):
                self._err_cls = err_cls

            def run(self, _names, inputs):
                if not np.array_equal(inputs['pixel_values'], test_page_pixels):
                    raise self._err_cls('directml pp run failed')
                return [np.full((1, 1, 6), 0.9, dtype=np.float32)]

        def fake_processor(*, images, return_tensors):
            arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
            return {
                'pixel_values': SimpleNamespace(numpy=lambda a=arr: a),
                'target_sizes': [(images.height, images.width)],
            }

        def fake_post_process(outputs, target_sizes=None, **kwargs):
            boxes = right_box if float(outputs.last_hidden_state[0, 0, 0]) > 0.6 else other_box
            return [{'boxes': boxes, 'scores': np.full(len(boxes), 0.9, dtype=np.float32)}]

        fake_processor.post_process_object_detection = fake_post_process

        class _FakeCpuPPModel:
            def eval(self):
                return self

            def __call__(self, **batch):
                is_test = np.array_equal(batch['pixel_values'].numpy(), test_page_pixels)
                return SimpleNamespace(
                    last_hidden_state=np.full((1, 1, 6), 0.9 if is_test else 0.3, dtype=np.float32)
                )

        fake_torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        fake_transformers = SimpleNamespace(
            AutoImageProcessor=SimpleNamespace(from_pretrained=lambda *_a, **_kw: fake_processor),
            AutoModelForObjectDetection=SimpleNamespace(from_pretrained=lambda *_a, **_kw: _FakeCpuPPModel()),
        )

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(
            sys.modules,
            {**modules, 'torch': fake_torch, 'transformers': fake_transformers},
        ), mock.patch('sys.stderr', io.StringIO()):
            folder = Path(tmp)
            nar_graph = folder / 'nar.onnx'
            charspot_graph = folder / 'charspot.onnx'
            charspot_cpu_graph = folder / 'model.onnx'
            pp_graph = folder / 'pp.onnx'
            for path in (nar_graph, charspot_graph, charspot_cpu_graph, pp_graph):
                path.write_bytes(path.name.encode('ascii'))

            nar_assets = SimpleNamespace(
                model='nar-r16',
                folder=folder,
                graph=nar_graph,
                source={'revision': 'r1'},
                runtime_lock_sha='lock-sha',
                vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                preprocess=NarPreprocess,
            )
            charspot_assets = SimpleNamespace(
                model='charspot-small',
                folder=folder,
                graph=charspot_graph,
                source={'revision': 'r1'},
                runtime_lock_sha='lock-sha',
                vocab=VOCAB,
                manifest={'candidateCapacity': 4, 'characterCapacity': 4},
                core=SimpleNamespace(
                    preprocess=charspot_preprocess,
                    result=lambda selected, ids, boxes, scores, factors, vocab: {
                        'text': ''.join(vocab[int(ids[i])] for i in selected),
                        'chars': [],
                    },
                ),
            )
            pp_assets = SimpleNamespace(
                folder=folder,
                graph=pp_graph,
                entry={'postprocess': {'threshold': 0.5}},
            )

            for err_name, err_cls in ort_errors.items():
                for stage in ('open', 'run'):
                    for model, assets in (('nar-r16', nar_assets), ('charspot-small', charspot_assets)):
                        with self.subTest(model=model, error=err_name, stage=stage):
                            def make_ocr_session(provider, _opts, m=model, st=stage, ec=err_cls):
                                if provider == 'DmlExecutionProvider':
                                    if st == 'open':
                                        raise ec('directml open failed')
                                    return _FailingRunNarSession(ec) if m == 'nar-r16' else _FailingRunCharSpotSession(ec)
                                return NarSession() if m == 'nar-r16' else _CpuCharSpotSession()

                            ort = _FakeOrt(providers, make_ocr_session)
                            engine = DeviceEngine(
                                'OCR',
                                'auto',
                                lambda pref, a=assets, o=ort, m=model, en=err_name, st=stage: select_backend(
                                    m,
                                    pref,
                                    [dml_adapter],
                                    [],
                                    providers,
                                    lambda cand: OnnxOCR(a, cand, o, folder / f'{m}-{en}-{st}-{cand.backend}'),
                                ),
                                cpu_backend='cpu',
                            )
                            try:
                                if stage == 'open':
                                    self.assertEqual(engine.execution()['device'], 'cpu')
                                    self.assertFalse(engine.execution()['gpuLost'])
                                else:
                                    self.assertEqual(engine.execution()['device'], 'gpu')
                                    self.assertFalse(engine.execution()['gpuLost'])

                                results, state = engine.run(lambda b: b.read_many([crop]))
                                self.assertEqual([r['text'] for r in results], ['あ'])
                                self.assertEqual(state.backend.candidate.backend, 'cpu')
                                self.assertEqual(engine.execution(state)['device'], 'cpu')
                                self.assertIs(engine.execution(state)['gpuLost'], stage == 'run')
                            finally:
                                engine.close()

                    with self.subTest(model='ppocrv6-small', error=err_name, stage=stage):
                        def make_pp_session(provider, _opts, st=stage, ec=err_cls):
                            if provider == 'DmlExecutionProvider' and st == 'open':
                                raise ec('directml pp open failed')
                            return _FailingRunPPSession(ec)

                        ort = _FakeOrt(providers, make_pp_session)
                        engine = DeviceEngine(
                            'Detector',
                            'auto',
                            lambda pref, o=ort, en=err_name, st=stage: select_backend(
                                'ppocrv6-small',
                                pref,
                                [dml_adapter],
                                [],
                                providers,
                                lambda cand: PPBackend(pp_assets, cand, o, folder / f'pp-{en}-{st}-{cand.backend}'),
                            ),
                            cpu_backend='pytorch',
                        )
                        try:
                            if stage == 'open':
                                self.assertEqual(engine.execution()['device'], 'cpu')
                                self.assertFalse(engine.execution()['gpuLost'])
                            else:
                                self.assertEqual(engine.execution()['device'], 'gpu')
                                self.assertFalse(engine.execution()['gpuLost'])

                            found, state = engine.run(lambda b: b.polygons(other_page))
                            self.assertTrue(np.array_equal(found['boxes'], other_box))
                            self.assertEqual(state.backend.candidate.backend, 'cpu')
                            self.assertEqual(engine.execution(state)['device'], 'cpu')
                            self.assertEqual(engine.execution(state)['backend'], 'pytorch')
                            self.assertIs(engine.execution(state)['gpuLost'], stage == 'run')
                        finally:
                            engine.close()

    def test_readings_preserve_crop_order_on_cuda_and_directml(self):
        wang = ocr_backend.test_picture()
        square = black_square((32, 64))
        white = Image.new('RGB', (32, 64), 'white')
        items = (('王', wang), ('あ', square), ('', white))
        orders = (
            (0, 1, 2),
            (2, 1, 0),
            (1, 2, 0),
            (2, 0, 1),
            (0, 2, 1),
            (1, 0, 2),
        )
        fake_torch = SimpleNamespace(inference_mode=contextlib.nullcontext)

        for model in ('nar-r16', 'charspot-small'):
            for backend_kind in ('cuda-native', 'directml'):
                with (
                    self.subTest(model=model, backend=backend_kind),
                    mock.patch.dict(sys.modules, {'torch': fake_torch}),
                ):
                    if backend_kind == 'cuda-native':
                        if model == 'nar-r16':
                            backend = NativeCudaOCRSilentTests._nar(CudaNar())
                        else:
                            backend = _native_cuda_ocr('charspot-small', obj=CudaCharSpot())
                    else:
                        if model == 'nar-r16':
                            backend = self._nar(NarSession())
                        else:
                            backend = self._charspot({
                                (256, 512): CharSpotSession(),
                                (512, 256): CharSpotSession(),
                            })

                    for perm in orders:
                        crops = [items[i][1] for i in perm]
                        expected = [items[i][0] for i in perm]
                        results = backend.read_many(crops)
                        self.assertEqual([r['text'] for r in results], expected)
                        if model == 'nar-r16':
                            self.assertEqual(nar_text([r['ids'] for r in results]), expected)

    def test_nar_cut_flag_depends_only_on_whether_eos_appears_in_161_slots(self):
        def decode_ids(ids):
            texts = []
            for row in ids:
                values = row.tolist()
                stop = values.index(EOS) if EOS in values else len(values)
                texts.append(''.join(VOCAB[i] for i in values[:stop]))
            return texts

        def make_row(shown, eos_slot):
            if shown == '王':
                row = np.full(161, EOS, dtype=np.int64)
                row[0] = VOCAB.index('王')
                return row
            row = np.full(161, VOCAB.index('あ'), dtype=np.int64)
            if eos_slot is not None:
                row[eos_slot] = EOS
                row[eos_slot + 1:] = VOCAB.index('玉')
            return row

        class _SlotNarSession(NarSession):
            def __init__(self, eos_slot):
                super().__init__()
                self._eos_slot = eos_slot

            def run(self, _names, inputs):
                pictures = [
                    pixels[:used.any(1).sum(), :used.any(0).sum()]
                    for pixels, used in zip(inputs['P'], inputs['V'])
                ]
                shown = self.answer(pictures)
                return [np.stack([make_row(text, self._eos_slot) for text in shown])]

        class _SlotCudaNar(CudaNar):
            def __init__(self, eos_slot):
                super().__init__()
                self._eos_slot = eos_slot

            def ids(self, arrays):
                shown = self.answer(arrays)
                return np.stack([make_row(text, self._eos_slot) for text in shown])

        crop = black_square((32, 64))
        fake_torch = SimpleNamespace(inference_mode=contextlib.nullcontext)
        cases = (
            (0, False, ''),
            (40, False, 'あ' * 40),
            (160, False, 'あ' * 160),
            (None, True, 'あ' * 161),
        )

        for backend_kind in ('directml', 'cuda-native'):
            for eos_slot, expected_cut, expected_text in cases:
                with (
                    self.subTest(backend=backend_kind, eos_slot=eos_slot),
                    mock.patch.dict(sys.modules, {'torch': fake_torch}),
                    mock.patch('sys.stderr', io.StringIO()),
                ):
                    if backend_kind == 'directml':
                        reader = _SlotNarSession(eos_slot)
                        backend = self._nar(reader)
                    else:
                        reader = _SlotCudaNar(eos_slot)
                        backend = NativeCudaOCRSilentTests._nar(reader)
                    backend.assets.vocab = SimpleNamespace(eos=EOS, decode=decode_ids)

                    [result] = backend.read_many([crop])
                    self.assertIs(result['cut'], expected_cut)
                    self.assertEqual(result['text'], expected_text)
                    self.assertEqual(len(result['ids']), 161)
                    if eos_slot is None:
                        self.assertNotIn(EOS, result['ids'])
                    else:
                        self.assertEqual(result['ids'][eos_slot], EOS)


class NativeCudaOCRSilentTests(unittest.TestCase):
    crop = Image.new('RGB', (16, 16), 'white')

    @staticmethod
    def _nar(obj):
        backend = NativeCudaOCR.__new__(NativeCudaOCR)
        backend.candidate = CUDA_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.api = SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
        backend.assets = SimpleNamespace(model='nar-r16', vocab=SimpleNamespace(eos=EOS, decode=nar_text))
        backend.obj = obj
        return backend

    def test_charspot_batch_without_text_checks_the_test_picture(self):
        reader = CudaCharSpot(blank='　')
        self.assertEqual(_native_cuda_ocr('charspot-small', obj=reader).read_many([self.crop]), [{'text': '　'}])
        self.assertEqual(reader.seen, [[''], ['王']])
        self.assertEqual(reader.shapes, [[(16, 16)], [(64, 64)]])
        for mode in BROKEN:
            with self.subTest(mode=mode):
                reader = CudaCharSpot(mode)
                with self.assertRaises(BackendUnavailable):
                    _native_cuda_ocr('charspot-small', obj=reader).read_many([self.crop])
                self.assertEqual(reader.seen, [[''], ['王']])

    def test_nar_batch_without_text_checks_the_test_picture(self):
        reader = CudaNar()
        self.assertEqual(self._nar(reader).read_many([self.crop])[0]['text'], '')
        self.assertEqual(reader.seen, [[''], ['王']])
        for mode in BROKEN:
            with self.subTest(mode=mode):
                reader = CudaNar(mode)
                with self.assertRaises(BackendUnavailable):
                    self._nar(reader).read_many([self.crop])
                self.assertEqual(reader.seen, [[''], ['王']])

    def test_batch_with_text_or_empty_batch_makes_no_extra_run(self):
        reader = CudaCharSpot()
        backend = _native_cuda_ocr('charspot-small', obj=reader)
        self.assertEqual(backend.read_many([black_square((16, 16))]), [{'text': 'あ'}])
        self.assertEqual(reader.seen, [['あ']])
        self.assertEqual(backend.read_many([]), [])
        self.assertEqual(reader.seen, [['あ']])

    def test_silent_cuda_reader_checked_with_test_picture_for_batches_of_one_two_and_three(self):
        sizes = ((16, 16), (24, 16), (32, 24))
        for model in ('charspot-small', 'nar-r16'):
            for count in (1, 2, 3):
                crops = [Image.new('RGB', size, 'white') for size in sizes[:count]]
                for mode in ('healthy', *BROKEN):
                    with self.subTest(model=model, count=count, mode=mode):
                        if model == 'charspot-small':
                            reader = CudaCharSpot(mode)
                            backend = _native_cuda_ocr('charspot-small', obj=reader)
                        else:
                            reader = CudaNar(mode)
                            backend = self._nar(reader)
                        if mode == 'healthy':
                            read = backend.read_many(crops)
                            self.assertEqual([r['text'] for r in read], [''] * count)
                        else:
                            with self.assertRaises(BackendUnavailable):
                                backend.read_many(crops)
                        self.assertEqual(reader.seen, [[''] * count, ['王']])
                        if model == 'charspot-small':
                            self.assertEqual(reader.shapes, [list(sizes[:count]), [(64, 64)]])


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


class CatalogOCRCapacityTests(unittest.TestCase):
    def test_constructed_catalog_ocr_falls_back_to_cpu_for_oversized_crop_and_keeps_gpu(self):
        class _SeeingBackend:
            def __init__(self, candidate, fingerprint, *, max_width=None):
                self.candidate = candidate
                self.fingerprint = fingerprint
                self._max_width = max_width
                self.closed = False
                self.seen = []

            def read_many(self, images):
                texts = [see(image.convert('RGB')) for image in images]
                self.seen.append(texts)
                if self._max_width is not None and any(image.width > self._max_width for image in images):
                    raise CapacityExceeded('crop wider than GPU canvas limit')
                return [{'text': text} for text in texts]

            def close(self):
                self.closed = True

        fake_ort = SimpleNamespace(
            __file__=str(ocr_runtime.ROOT / '.runtime/reader-venv/Lib/site-packages/_fake_ort_init.py'),
            __version__='1.24.4',
        )
        opened = []
        gpu_backends = []
        cpu_backends = []

        def fake_assets(model):
            return SimpleNamespace(
                model=model,
                source={'name': 'CharSpot small', 'revision': 'r1', 'license': 'MIT'},
            )

        def fake_open_ocr(assets, device, ort, output):
            self.assertEqual(assets.model, 'charspot-small')
            self.assertIs(ort, fake_ort)
            opened.append(device)
            if device == 'cpu':
                backend = _SeeingBackend(CPU_CANDIDATE, 'cpu-fp')
                cpu_backends.append(backend)
                return backend, {'fallbacks': [], 'fallbackReason': None}
            if device == 'auto':
                backend = _SeeingBackend(DML_CANDIDATE, 'gpu-fp', max_width=128)
                gpu_backends.append(backend)
                return backend, {'fallbacks': [], 'fallbackReason': None}
            raise AssertionError(f'unexpected device {device}')

        settings = {'schemaVersion': 1, 'model': 'charspot-small', 'device': 'auto'}
        with (
            mock.patch.dict(sys.modules, {'onnxruntime': fake_ort}),
            mock.patch.object(ocr_runtime, 'OcrAssets', fake_assets),
            mock.patch.object(ocr_backend, 'open_ocr', fake_open_ocr),
        ):
            worker = CatalogOCR(settings)
            self.assertEqual(opened, ['auto'])
            self.assertEqual(len(gpu_backends), 1)
            gpu = gpu_backends[0]
            self.assertEqual(worker.health()['execution']['device'], 'gpu')
            self.assertFalse(worker.health()['execution']['gpuLost'])

            oversized_batch = [ocr_backend.test_picture(), black_square((200, 64))]
            cpu_results, cpu_info = worker.read_many_with_info(oversized_batch)
            self.assertEqual(opened, ['auto', 'cpu'])
            self.assertEqual(len(cpu_backends), 1)
            self.assertEqual([r['text'] for r in cpu_results], ['王', 'あ'])
            self.assertEqual(cpu_info['execution']['device'], 'cpu')
            self.assertFalse(cpu_info['execution']['gpuLost'])
            self.assertEqual(cpu_info['pipelineFingerprint'], 'cpu-fp')
            self.assertTrue(cpu_info['fallbackReason'])
            self.assertTrue(cpu_backends[0].closed)
            self.assertFalse(gpu.closed)
            self.assertIs(worker.engine.state.backend, gpu)
            self.assertEqual(worker.health()['execution']['device'], 'gpu')
            self.assertFalse(worker.health()['execution']['gpuLost'])

            normal_batch = [black_square((64, 64)), ocr_backend.test_picture()]
            gpu_results, gpu_info = worker.read_many_with_info(normal_batch)
            self.assertEqual(opened, ['auto', 'cpu'])
            self.assertEqual([r['text'] for r in gpu_results], ['あ', '王'])
            self.assertEqual(gpu_info['execution']['device'], 'gpu')
            self.assertEqual(gpu_info['execution']['backend'], 'directml')
            self.assertFalse(gpu_info['execution']['gpuLost'])
            self.assertEqual(gpu_info['pipelineFingerprint'], 'gpu-fp')
            self.assertEqual(gpu.seen, [['王', 'あ'], ['あ', '王']])
            self.assertEqual(cpu_backends[0].seen, [['王', 'あ']])

            worker.close()
            self.assertTrue(gpu.closed)


GPU_LIBRARY_ERRORS = (
    ('MemoryError', MemoryError),
    ('OSError', OSError),
    ('EngineError', type('EngineError', (Exception,), {})),
    ('NoSuchFile', type('NoSuchFile', (Exception,), {})),
    ('ModelLoaded', type('ModelLoaded', (Exception,), {})),
    ('KeyError', KeyError),
)


def _star_crop():
    """A 64x64 picture with two separate black boxes so `see()` reads '玉'."""
    img = Image.new('RGB', (64, 64), 'white')
    img.paste('black', (0, 0, 20, 5))
    img.paste('black', (40, 30, 64, 64))
    return img


class _ProfilingFakeOrt(_FakeOrt):
    def __init__(self, available_providers, make_session, *, on_end_profiling=None):
        super().__init__(available_providers, make_session)
        self._on_end_profiling = on_end_profiling
        self.opened_providers = []

    def InferenceSession(self, source, sess_options=None, providers=None):
        names = [p[0] if isinstance(p, tuple) else p for p in (providers or [])]
        primary = names[0]
        self.opened_providers.append(primary)
        session = super().InferenceSession(source, sess_options=sess_options, providers=providers)
        if self._on_end_profiling is not None:
            orig_end = session.end_profiling

            def end_profiling(p=primary, orig=orig_end):
                self._on_end_profiling(p)
                return orig()

            session.end_profiling = end_profiling
        return session


class _SeeingCpuCharSpotSession:
    def __init__(self):
        self.seen = []

    def run(self, _names, inputs):
        text = see(inputs['img'][0].transpose(1, 2, 0))
        self.seen.append([text])
        count = len(text)
        ids = np.array([VOCAB.index(ch) for ch in text], dtype=np.int64)
        order = np.arange(count, dtype=np.int64)
        return (
            np.zeros((count, 4), dtype=np.float32),
            np.ones((count,), dtype=np.float32),
            ids,
            order,
        )


def _make_catalog_assets(folder):
    nar_graph = folder / 'nar.onnx'
    charspot_graph = folder / 'charspot.onnx'
    charspot_cpu_graph = folder / 'model.onnx'
    pp_graph = folder / 'pp.onnx'
    for path in (nar_graph, charspot_graph, charspot_cpu_graph, pp_graph):
        path.write_bytes(path.name.encode('ascii'))
    nar_assets = SimpleNamespace(
        model='nar-r16',
        folder=folder,
        graph=nar_graph,
        source={'revision': 'r1'},
        runtime_lock_sha='lock-sha',
        vocab=SimpleNamespace(eos=EOS, decode=nar_text),
        preprocess=NarPreprocess,
    )
    charspot_assets = SimpleNamespace(
        model='charspot-small',
        folder=folder,
        graph=charspot_graph,
        source={'revision': 'r1'},
        runtime_lock_sha='lock-sha',
        vocab=VOCAB,
        manifest={'candidateCapacity': 4, 'characterCapacity': 4},
        core=SimpleNamespace(
            preprocess=charspot_preprocess,
            result=lambda selected, ids, boxes, scores, factors, vocab: {
                'text': ''.join(vocab[int(ids[i])] for i in selected),
                'chars': [],
            },
        ),
    )
    pp_assets = SimpleNamespace(
        folder=folder,
        graph=pp_graph,
        entry={'postprocess': {'threshold': 0.5}},
    )
    return nar_assets, charspot_assets, pp_assets


class GpuLibraryExceptionTests(unittest.TestCase):
    def _pp_harness(self):
        test_page_img = detector_catalog.test_page()
        test_page_pixels = np.asarray(test_page_img.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        other_box = np.asarray([[[64, 64], [192, 64], [192, 192], [64, 192]]], dtype=np.float32)
        cpu_models = []

        def fake_processor(*, images, return_tensors):
            arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
            return {
                'pixel_values': SimpleNamespace(numpy=lambda a=arr: a),
                'target_sizes': [(images.height, images.width)],
            }

        def fake_post_process(outputs, target_sizes=None, **kwargs):
            boxes = right_box if float(outputs.last_hidden_state[0, 0, 0]) > 0.6 else other_box
            return [{'boxes': boxes, 'scores': np.full(len(boxes), 0.9, dtype=np.float32)}]

        fake_processor.post_process_object_detection = fake_post_process

        class _FakeCpuPPModel:
            def __init__(self):
                self.seen = []

            def eval(self):
                return self

            def __call__(self, **batch):
                is_test = np.array_equal(batch['pixel_values'].numpy(), test_page_pixels)
                self.seen.append('test' if is_test else 'other')
                return SimpleNamespace(
                    last_hidden_state=np.full((1, 1, 6), 0.9 if is_test else 0.3, dtype=np.float32)
                )

        def make_cpu_model(*_a, **_kw):
            model = _FakeCpuPPModel()
            cpu_models.append(model)
            return model

        fake_torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        fake_transformers = SimpleNamespace(
            AutoImageProcessor=SimpleNamespace(from_pretrained=lambda *_a, **_kw: fake_processor),
            AutoModelForObjectDetection=SimpleNamespace(from_pretrained=make_cpu_model),
        )
        return test_page_pixels, right_box, other_box, cpu_models, fake_torch, fake_transformers

    def test_any_gpu_library_exception_during_run_rereads_whole_page_on_cpu(self):
        """any GPU-library exception during run makes Auto close GPU, reread the whole page on CPU, gpuLost=True."""
        modules, _ = _fake_ort_modules()
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']
        page = [black_square((32, 64)), _star_crop()]
        other_page = black_square((256, 256))

        class _FailingOnStarNarSession(NarSession):
            def __init__(self, err_cls):
                super().__init__()
                self._err_cls = err_cls

            def run(self, names, inputs):
                pictures = [
                    pixels[:used.any(1).sum(), :used.any(0).sum()]
                    for pixels, used in zip(inputs['P'], inputs['V'])
                ]
                if any(see(pic) == '玉' for pic in pictures):
                    raise self._err_cls('directml nar run failed')
                return super().run(names, inputs)

        class _FailingOnStarCharSpotSession(CharSpotSession):
            def __init__(self, err_cls):
                super().__init__()
                self._err_cls = err_cls

            def run(self, names, inputs):
                padded = inputs['img']
                rows, columns = np.where(padded[0, 3] == 1)
                shown = see(padded[0, :3, :rows.max() + 1, :columns.max() + 1].transpose(1, 2, 0))
                if shown == '玉':
                    raise self._err_cls('directml charspot run failed')
                return super().run(names, inputs)

        class _FailingCudaCharSpot(CudaCharSpot):
            def __init__(self, err_cls, fail_at):
                super().__init__()
                self._err_cls = err_cls
                self._fail_at = fail_at
                self.last_seen = []
                net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])
                self.dense = net
                self.tail = net

            def read_many(self, images):
                shown = [see(image.convert('RGB')) for image in images]
                self.last_seen = shown
                if self._fail_at == 'read_many' and '玉' in shown:
                    raise self._err_cls('cuda charspot read_many failed')
                return super().read_many(images)

        class _FailingCudaNar(CudaNar):
            def __init__(self, err_cls, fail_at):
                super().__init__()
                self._err_cls = err_cls
                self._fail_at = fail_at
                self.last_seen = []
                self.net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])

            def ids(self, arrays):
                shown = [see(arr) for arr in arrays]
                self.last_seen = shown
                if self._fail_at == 'ids' and '玉' in shown:
                    raise self._err_cls('cuda nar ids failed')
                return super().ids(arrays)

        test_page_pixels, _right_box, other_box, cpu_models, fake_torch, fake_transformers = self._pp_harness()

        class _FailingPPSession:
            def __init__(self, err_cls):
                self._err_cls = err_cls

            def run(self, _names, inputs):
                if not np.array_equal(inputs['pixel_values'], test_page_pixels):
                    raise self._err_cls('directml pp run failed')
                return [np.full((1, 1, 6), 0.9, dtype=np.float32)]

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(
            sys.modules,
            {**modules, 'torch': fake_torch, 'transformers': fake_transformers},
        ), mock.patch('sys.stderr', io.StringIO()):
            folder = Path(tmp)
            nar_assets, charspot_assets, pp_assets = _make_catalog_assets(folder)

            for err_name, err_cls in GPU_LIBRARY_ERRORS:
                # 1) DirectML NAR and CharSpot
                for model, assets in (('nar-r16', nar_assets), ('charspot-small', charspot_assets)):
                    with self.subTest(backend='directml', model=model, error=err_name):
                        cpu_sessions = []
                        gpu_backends = []

                        def make_session(provider, _opts, m=model, ec=err_cls, cs=cpu_sessions):
                            if provider == 'DmlExecutionProvider':
                                return _FailingOnStarNarSession(ec) if m == 'nar-r16' else _FailingOnStarCharSpotSession(ec)
                            sess = NarSession() if m == 'nar-r16' else _SeeingCpuCharSpotSession()
                            cs.append(sess)
                            return sess

                        ort = _ProfilingFakeOrt(providers, make_session)

                        def factory(cand, a=assets, o=ort, m=model, en=err_name, gb=gpu_backends):
                            b = OnnxOCR(a, cand, o, folder / f'o1-{m}-{en}-{cand.backend}')
                            if cand.backend == 'directml':
                                gb.append(b)
                            return b

                        engine = DeviceEngine(
                            'OCR',
                            'auto',
                            lambda pref, m=model, fac=factory: select_backend(
                                m, pref, [dml_adapter], [], providers, fac
                            ),
                            cpu_backend='cpu',
                        )
                        try:
                            self.assertEqual(engine.execution()['device'], 'gpu')
                            self.assertFalse(engine.execution()['gpuLost'])
                            self.assertEqual(cpu_sessions, [])

                            results, state = engine.run(lambda b: b.read_many(page))
                            self.assertEqual([r['text'] for r in results], ['あ', '玉'])
                            self.assertTrue(gpu_backends[0].closed)
                            self.assertEqual(state.backend.candidate.backend, 'cpu')
                            self.assertEqual(engine.execution(state)['device'], 'cpu')
                            self.assertTrue(engine.execution(state)['gpuLost'])
                            self.assertEqual(cpu_sessions[-1].seen, [['あ'], ['玉']])
                        finally:
                            engine.close()

                # 2) DirectML PP detector
                with self.subTest(backend='directml', model='ppocrv6-small', error=err_name):
                    cpu_models.clear()
                    gpu_backends = []
                    ort = _ProfilingFakeOrt(providers, lambda _p, _o, ec=err_cls: _FailingPPSession(ec))

                    def pp_factory(cand, o=ort, en=err_name, gb=gpu_backends):
                        b = PPBackend(pp_assets, cand, o, folder / f'o1-pp-{en}-{cand.backend}')
                        if cand.backend == 'directml':
                            gb.append(b)
                        return b

                    engine = DeviceEngine(
                        'Detector',
                        'auto',
                        lambda pref, fac=pp_factory: select_backend(
                            'ppocrv6-small', pref, [dml_adapter], [], providers, fac
                        ),
                        cpu_backend='pytorch',
                    )
                    try:
                        self.assertEqual(engine.execution()['device'], 'gpu')
                        self.assertFalse(engine.execution()['gpuLost'])
                        self.assertEqual(cpu_models, [])

                        found, state = engine.run(lambda b: b.polygons(other_page))
                        self.assertTrue(np.array_equal(found['boxes'], other_box))
                        self.assertIsNone(gpu_backends[0].session)
                        self.assertEqual(state.backend.candidate.backend, 'cpu')
                        self.assertEqual(engine.execution(state)['device'], 'cpu')
                        self.assertEqual(engine.execution(state)['backend'], 'pytorch')
                        self.assertTrue(engine.execution(state)['gpuLost'])
                        self.assertEqual(len(cpu_models), 1)
                        self.assertEqual(cpu_models[0].seen, ['test', 'other'])
                    finally:
                        engine.close()

                # 3) Native CUDA NAR (ids / synchronize) and CharSpot (read_many / synchronize)
                cuda_cases = (
                    ('charspot-small', charspot_assets, 'read_many'),
                    ('charspot-small', charspot_assets, 'synchronize'),
                    ('nar-r16', nar_assets, 'ids'),
                    ('nar-r16', nar_assets, 'synchronize'),
                )
                for model, assets, fail_at in cuda_cases:
                    with self.subTest(backend='cuda-native', model=model, fail_at=fail_at, error=err_name):
                        cpu_sessions = []
                        gpu_backends = []

                        def make_cpu_session(_provider, _opts, m=model, cs=cpu_sessions):
                            sess = NarSession() if m == 'nar-r16' else _SeeingCpuCharSpotSession()
                            cs.append(sess)
                            return sess

                        ort = _ProfilingFakeOrt(['CPUExecutionProvider'], make_cpu_session)

                        def fake_native_backend(a, index, ec=err_cls, fa=fail_at):
                            reader = (
                                _FailingCudaCharSpot(ec, fa)
                                if a.model == 'charspot-small'
                                else _FailingCudaNar(ec, fa)
                            )

                            def sync(_device, r=reader, err=ec, where=fa):
                                if where == 'synchronize' and '玉' in r.last_seen:
                                    raise err('cuda synchronize failed')

                            api = SimpleNamespace(device=f'cuda:{index}', synchronize=sync)
                            return reader, api, {'device': f'cuda:{index}'}

                        def cuda_factory(cand, a=assets, o=ort, m=model, en=err_name, fa=fail_at, gb=gpu_backends):
                            if cand.backend == 'cuda-native':
                                b = NativeCudaOCR(a, cand)
                                gb.append(b)
                                return b
                            return OnnxOCR(a, cand, o, folder / f'o1-cuda-{m}-{fa}-{en}-{cand.backend}')

                        with mock.patch.object(ocr_catalog, 'native_backend', fake_native_backend):
                            engine = DeviceEngine(
                                'OCR',
                                'auto',
                                lambda pref, m=model, fac=cuda_factory: select_backend(
                                    m, pref, [], [cuda_device], ['CPUExecutionProvider'], fac
                                ),
                                cpu_backend='cpu',
                            )
                            try:
                                self.assertEqual(engine.execution()['device'], 'gpu')
                                self.assertEqual(engine.execution()['backend'], 'cuda-native')
                                self.assertFalse(engine.execution()['gpuLost'])
                                self.assertEqual(cpu_sessions, [])

                                results, state = engine.run(lambda b: b.read_many(page))
                                self.assertEqual([r['text'] for r in results], ['あ', '玉'])
                                self.assertTrue(gpu_backends[0].closed)
                                self.assertIsNone(gpu_backends[0].obj)
                                self.assertEqual(state.backend.candidate.backend, 'cpu')
                                self.assertEqual(engine.execution(state)['device'], 'cpu')
                                self.assertTrue(engine.execution(state)['gpuLost'])
                                self.assertEqual(cpu_sessions[-1].seen, [['あ'], ['玉']])
                            finally:
                                engine.close()

    def test_any_gpu_library_exception_on_open_or_end_profiling_falls_back_or_refuses_gpu(self):
        """GPU-library exceptions on open or end_profiling start Auto on CPU (gpuLost=False) and refuse manual GPU."""
        modules, _ = _fake_ort_modules()
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']
        page = [black_square((32, 64)), _star_crop()]
        other_page = black_square((256, 256))
        test_page_pixels, _right_box, other_box, cpu_models, fake_torch, fake_transformers = self._pp_harness()

        class _HealthyPPSession:
            def __init__(self):
                self.seen = []

            def run(self, _names, inputs):
                is_test = np.array_equal(inputs['pixel_values'], test_page_pixels)
                self.seen.append('test' if is_test else 'other')
                return [np.full((1, 1, 6), 0.9 if is_test else 0.3, dtype=np.float32)]

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(
            sys.modules,
            {**modules, 'torch': fake_torch, 'transformers': fake_transformers},
        ), mock.patch('sys.stderr', io.StringIO()):
            folder = Path(tmp)
            nar_assets, charspot_assets, pp_assets = _make_catalog_assets(folder)

            for err_name, err_cls in GPU_LIBRARY_ERRORS:
                for stage in ('open', 'end_profiling'):
                    def make_end_hook(st=stage, ec=err_cls):
                        if st != 'end_profiling':
                            return None

                        def hook(provider):
                            if provider == 'DmlExecutionProvider':
                                raise ec('directml end_profiling failed')

                        return hook

                    # 1) NAR and CharSpot on DirectML
                    for model, assets in (('nar-r16', nar_assets), ('charspot-small', charspot_assets)):
                        with self.subTest(model=model, stage=stage, error=err_name):
                            dml_sessions = []
                            gpu_backends = []

                            def make_ocr_session(provider, _opts, m=model, st=stage, ec=err_cls, ds=dml_sessions):
                                if provider == 'DmlExecutionProvider':
                                    if st == 'open':
                                        raise ec('directml open failed')
                                    sess = NarSession() if m == 'nar-r16' else CharSpotSession()
                                    ds.append(sess)
                                    return sess
                                return NarSession() if m == 'nar-r16' else _SeeingCpuCharSpotSession()

                            ort_auto = _ProfilingFakeOrt(providers, make_ocr_session, on_end_profiling=make_end_hook())

                            def auto_factory(cand, a=assets, o=ort_auto, m=model, en=err_name, st=stage, gb=gpu_backends):
                                b = OnnxOCR(a, cand, o, folder / f'o2-{m}-{st}-{en}-{cand.backend}')
                                if cand.backend == 'directml':
                                    gb.append(b)
                                return b

                            engine = DeviceEngine(
                                'OCR',
                                'auto',
                                lambda pref, m=model, fac=auto_factory: select_backend(
                                    m, pref, [dml_adapter], [], providers, fac
                                ),
                                cpu_backend='cpu',
                            )
                            try:
                                self.assertEqual(engine.state.backend.candidate.backend, 'cpu')
                                self.assertEqual(engine.execution()['device'], 'cpu')
                                self.assertFalse(engine.execution()['gpuLost'])
                                self.assertTrue(engine.state.info['fallbackToCPU'])
                                self.assertEqual([f['backend'] for f in engine.state.info['fallbacks']], ['directml'])
                                self.assertTrue(gpu_backends[0].closed)
                                if stage == 'end_profiling':
                                    self.assertEqual(dml_sessions[0].seen, [['王']])

                                results, state = engine.run(lambda b: b.read_many(page))
                                self.assertEqual([r['text'] for r in results], ['あ', '玉'])
                                self.assertEqual(engine.execution(state)['device'], 'cpu')
                                self.assertFalse(engine.execution(state)['gpuLost'])
                            finally:
                                engine.close()

                            gpu_only_backends = []
                            ort_gpu = _ProfilingFakeOrt(providers, make_ocr_session, on_end_profiling=make_end_hook())

                            def gpu_factory(cand, a=assets, o=ort_gpu, m=model, en=err_name, st=stage, gb=gpu_only_backends):
                                b = OnnxOCR(a, cand, o, folder / f'o2-gpu-{m}-{st}-{en}-{cand.backend}')
                                if cand.backend == 'directml':
                                    gb.append(b)
                                return b

                            with self.assertRaises(BackendSelectionError) as ctx:
                                DeviceEngine(
                                    'OCR',
                                    'gpu',
                                    lambda pref, m=model, fac=gpu_factory: select_backend(
                                        m, pref, [dml_adapter], [], providers, fac
                                    ),
                                    cpu_backend='cpu',
                                )
                            self.assertEqual([a['backend'] for a in ctx.exception.attempts], ['directml'])
                            self.assertNotIn('CPUExecutionProvider', ort_gpu.opened_providers)
                            self.assertTrue(gpu_only_backends[0].closed)

                    # 2) PP detector on DirectML
                    with self.subTest(model='ppocrv6-small', stage=stage, error=err_name):
                        cpu_models.clear()
                        dml_sessions = []
                        gpu_backends = []

                        def make_pp_session(provider, _opts, st=stage, ec=err_cls, ds=dml_sessions):
                            if provider == 'DmlExecutionProvider' and st == 'open':
                                raise ec('directml pp open failed')
                            sess = _HealthyPPSession()
                            ds.append(sess)
                            return sess

                        ort_auto = _ProfilingFakeOrt(providers, make_pp_session, on_end_profiling=make_end_hook())

                        def pp_auto_factory(cand, o=ort_auto, en=err_name, st=stage, gb=gpu_backends):
                            b = PPBackend(pp_assets, cand, o, folder / f'o2-pp-{st}-{en}-{cand.backend}')
                            if cand.backend == 'directml':
                                gb.append(b)
                            return b

                        engine = DeviceEngine(
                            'Detector',
                            'auto',
                            lambda pref, fac=pp_auto_factory: select_backend(
                                'ppocrv6-small', pref, [dml_adapter], [], providers, fac
                            ),
                            cpu_backend='pytorch',
                        )
                        try:
                            self.assertEqual(engine.state.backend.candidate.backend, 'cpu')
                            self.assertEqual(engine.execution()['device'], 'cpu')
                            self.assertEqual(engine.execution()['backend'], 'pytorch')
                            self.assertFalse(engine.execution()['gpuLost'])
                            self.assertTrue(engine.state.info['fallbackToCPU'])
                            self.assertEqual([f['backend'] for f in engine.state.info['fallbacks']], ['directml'])
                            self.assertIsNone(gpu_backends[0].session)
                            if stage == 'end_profiling':
                                self.assertEqual(dml_sessions[0].seen, ['test'])

                            found, state = engine.run(lambda b: b.polygons(other_page))
                            self.assertTrue(np.array_equal(found['boxes'], other_box))
                            self.assertEqual(engine.execution(state)['device'], 'cpu')
                            self.assertFalse(engine.execution(state)['gpuLost'])
                        finally:
                            engine.close()

                        cpu_models.clear()
                        gpu_only_backends = []
                        ort_gpu = _ProfilingFakeOrt(providers, make_pp_session, on_end_profiling=make_end_hook())

                        def pp_gpu_factory(cand, o=ort_gpu, en=err_name, st=stage, gb=gpu_only_backends):
                            b = PPBackend(pp_assets, cand, o, folder / f'o2-gpu-pp-{st}-{en}-{cand.backend}')
                            if cand.backend == 'directml':
                                gb.append(b)
                            return b

                        with self.assertRaises(BackendSelectionError) as ctx:
                            DeviceEngine(
                                'Detector',
                                'gpu',
                                lambda pref, fac=pp_gpu_factory: select_backend(
                                    'ppocrv6-small', pref, [dml_adapter], [], providers, fac
                                ),
                                cpu_backend='pytorch',
                            )
                        self.assertEqual([a['backend'] for a in ctx.exception.attempts], ['directml'])
                        self.assertEqual(cpu_models, [])
                        self.assertIsNone(gpu_only_backends[0].session)

    def test_native_cuda_open_errors_advance_auto_while_value_error_stops_start(self):
        """ImportError/OSError/MemoryError/RuntimeError on CUDA open advance Auto; ValueError stops start."""
        modules, _ = _fake_ort_modules()
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(sys.modules, modules):
            folder = Path(tmp)
            nar_assets, _charspot_assets, _pp_assets = _make_catalog_assets(folder)

            for err_cls in (ImportError, OSError, MemoryError, RuntimeError):
                def failing_native(_assets, _index, ec=err_cls):
                    raise ec(f'cuda open {ec.__name__}')

                with mock.patch.object(ocr_catalog, 'native_backend', failing_native):
                    with self.subTest(error=err_cls.__name__, next_device='directml'):
                        ort = _ProfilingFakeOrt(
                            ['DmlExecutionProvider', 'CPUExecutionProvider'],
                            lambda _provider, _opts: NarSession(),
                        )
                        hw = {
                            'adapters': [dml_adapter],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        backend, selection = ocr_backend.open_ocr(
                            nar_assets, 'auto', ort, folder / f'o4-dml-{err_cls.__name__}', hardware=hw
                        )
                        try:
                            self.assertEqual(backend.candidate.backend, 'directml')
                            self.assertEqual(selection['execution']['device'], 'gpu')
                            self.assertEqual(selection['execution']['backend'], 'directml')
                            self.assertFalse(selection['fallbackToCPU'])
                            self.assertEqual([f['backend'] for f in selection['fallbacks']], ['cuda-native'])
                            self.assertEqual(backend.read_many([black_square()])[0]['text'], 'あ')
                        finally:
                            backend.close()

                    with self.subTest(error=err_cls.__name__, next_device='cpu'):
                        ort = _ProfilingFakeOrt(['CPUExecutionProvider'], lambda _provider, _opts: NarSession())
                        hw = {
                            'adapters': [],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        backend, selection = ocr_backend.open_ocr(
                            nar_assets, 'auto', ort, folder / f'o4-cpu-{err_cls.__name__}', hardware=hw
                        )
                        try:
                            self.assertEqual(backend.candidate.backend, 'cpu')
                            self.assertEqual(selection['execution']['device'], 'cpu')
                            self.assertTrue(selection['fallbackToCPU'])
                            self.assertEqual([f['backend'] for f in selection['fallbacks']], ['cuda-native'])
                            self.assertEqual(backend.read_many([black_square()])[0]['text'], 'あ')
                        finally:
                            backend.close()

                        ort_gpu = _ProfilingFakeOrt(['CPUExecutionProvider'], lambda _provider, _opts: NarSession())
                        with self.assertRaises(BackendSelectionError) as ctx:
                            ocr_backend.open_ocr(
                                nar_assets, 'gpu', ort_gpu, folder / f'o4-gpu-{err_cls.__name__}', hardware=hw
                            )
                        self.assertEqual([a['backend'] for a in ctx.exception.attempts], ['cuda-native'])
                        self.assertEqual(ort_gpu.opened_providers, [])

            def tampered_native(_assets, _index):
                raise ValueError('pinned cuda files changed')

            with mock.patch.object(ocr_catalog, 'native_backend', tampered_native):
                for pref in ('auto', 'gpu'):
                    with self.subTest(error='ValueError', pref=pref):
                        ort = _ProfilingFakeOrt(
                            ['DmlExecutionProvider', 'CPUExecutionProvider'],
                            lambda _provider, _opts: NarSession(),
                        )
                        hw = {
                            'adapters': [dml_adapter],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        with self.assertRaises(ValueError) as ctx:
                            ocr_backend.open_ocr(nar_assets, pref, ort, folder / f'o4-val-{pref}', hardware=hw)
                        self.assertIs(type(ctx.exception), ValueError)
                        self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                        self.assertIn('pinned cuda files changed', str(ctx.exception))
                        self.assertEqual(ort.opened_providers, [])

    def test_native_backend_wraps_device_name_and_ctor_errors_but_propagates_keyboard_interrupt(self):
        modules, _ = _fake_ort_modules()
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        page = [black_square((32, 64)), _star_crop()]

        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp).resolve()
            nar_assets, _charspot_assets, _pp_assets = _make_catalog_assets(folder)
            pkg = '_fake_cuda_native_errors_pkg'
            backends_dir = folder / pkg / 'backends'
            backends_dir.mkdir(parents=True)
            (folder / pkg / '__init__.py').write_text('', encoding='utf-8')
            (backends_dir / '__init__.py').write_text('', encoding='utf-8')
            (backends_dir / 'cuda.py').write_text('CudaBackend = None\n', encoding='utf-8')
            nar_assets.package = pkg

            def make_case(where, err_cls):
                name_queries = []
                ctor_calls = []

                def get_device_name(index):
                    name_queries.append(index)
                    if where == 'get_device_name':
                        raise err_cls('device name failed')
                    return f'Fake GPU {index}'

                def make_cuda_backend(*_args, **kwargs):
                    ctor_calls.append(kwargs.get('device'))
                    if where == 'ctor':
                        raise err_cls('ctor failed')
                    reader = CudaNar()
                    reader.net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])
                    return reader

                fake_torch = SimpleNamespace(
                    __version__='2.5.0',
                    version=SimpleNamespace(cuda='12.4', hip=None),
                    cuda=SimpleNamespace(
                        is_available=lambda: True,
                        get_device_name=get_device_name,
                        synchronize=lambda *_args: None,
                    ),
                    inference_mode=contextlib.nullcontext,
                )
                return fake_torch, make_cuda_backend, name_queries, ctor_calls

            for where in ('get_device_name', 'ctor'):
                for err_cls in (AssertionError, ValueError, KeyError, MemoryError):
                    with self.subTest(where=where, error=err_cls.__name__):
                        fake_torch, make_cuda_backend, name_queries, ctor_calls = make_case(where, err_cls)
                        with (
                            mock.patch.dict(sys.modules, {**modules, 'torch': fake_torch}),
                            mock.patch.object(sys, 'path', [str(folder), *sys.path]),
                            mock.patch('sys.stderr', io.StringIO()),
                        ):
                            importlib.invalidate_caches()
                            mod = importlib.import_module(pkg + '.backends.cuda')
                            mod.CudaBackend = make_cuda_backend

                            with self.assertRaises(BackendUnavailable) as ctx:
                                ocr_catalog.native_backend(nar_assets, 0)
                            self.assertIn(err_cls.__name__, str(ctx.exception))
                            if where == 'get_device_name':
                                self.assertEqual(name_queries, [0])
                            else:
                                self.assertEqual(ctor_calls, ['cuda:0'])

                            name_queries.clear()
                            ctor_calls.clear()
                            cpu_sessions = []

                            def make_cpu_session(_provider, _opts, cs=cpu_sessions):
                                sess = NarSession()
                                cs.append(sess)
                                return sess

                            ort = _ProfilingFakeOrt(['CPUExecutionProvider'], make_cpu_session)
                            hw = {
                                'adapters': [],
                                'cudaDevices': [cuda_device],
                                'providers': ort.get_available_providers(),
                                'notes': [],
                            }
                            backend, selection = ocr_backend.open_ocr(
                                nar_assets, 'auto', ort, folder / f'auto-{where}-{err_cls.__name__}', hardware=hw
                            )
                            try:
                                self.assertEqual(backend.candidate.backend, 'cpu')
                                self.assertEqual(selection['execution']['device'], 'cpu')
                                self.assertEqual(selection['execution']['backend'], 'cpu')
                                self.assertTrue(selection['fallbackToCPU'])
                                self.assertEqual([f['backend'] for f in selection['fallbacks']], ['cuda-native'])
                                self.assertIn(err_cls.__name__, selection['fallbacks'][0]['reason'])
                                results = backend.read_many(page)
                                self.assertEqual([r['text'] for r in results], ['あ', '玉'])
                                self.assertEqual(ort.opened_providers, ['CPUExecutionProvider', 'CPUExecutionProvider'])
                                self.assertEqual(cpu_sessions[-1].seen, [['あ'], ['玉']])
                            finally:
                                backend.close()

                with self.subTest(where=where, error='KeyboardInterrupt'):
                    fake_torch, make_cuda_backend, name_queries, ctor_calls = make_case(where, KeyboardInterrupt)
                    with (
                        mock.patch.dict(sys.modules, {**modules, 'torch': fake_torch}),
                        mock.patch.object(sys, 'path', [str(folder), *sys.path]),
                    ):
                        importlib.invalidate_caches()
                        mod = importlib.import_module(pkg + '.backends.cuda')
                        mod.CudaBackend = make_cuda_backend

                        with self.assertRaises(KeyboardInterrupt):
                            ocr_catalog.native_backend(nar_assets, 0)
                        if where == 'get_device_name':
                            self.assertEqual(name_queries, [0])
                        else:
                            self.assertEqual(ctor_calls, ['cuda:0'])

                        ort = _ProfilingFakeOrt(['CPUExecutionProvider'], lambda _p, _o: NarSession())
                        hw = {
                            'adapters': [],
                            'cudaDevices': [cuda_device],
                            'providers': ort.get_available_providers(),
                            'notes': [],
                        }
                        with self.assertRaises(KeyboardInterrupt):
                            ocr_backend.open_ocr(
                                nar_assets, 'auto', ort, folder / f'kb-{where}', hardware=hw
                            )
                        self.assertEqual(ort.opened_providers, [])

    def test_native_backend_outside_pinned_folder_stays_value_error_and_never_constructs(self):
        modules, _ = _fake_ort_modules()
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }

        with tempfile.TemporaryDirectory() as tmp:
            pinned = (Path(tmp) / 'pinned').resolve()
            outside = (Path(tmp) / 'pinned_outside').resolve()
            pinned.mkdir()
            outside.mkdir()
            nar_assets, _charspot_assets, _pp_assets = _make_catalog_assets(pinned)
            pkg = '_fake_cuda_outside_pkg'
            for root in (pinned, outside):
                backends_dir = root / pkg / 'backends'
                backends_dir.mkdir(parents=True)
                (root / pkg / '__init__.py').write_text('', encoding='utf-8')
                (backends_dir / '__init__.py').write_text('', encoding='utf-8')
                (backends_dir / 'cuda.py').write_text('CudaBackend = None\n', encoding='utf-8')
            nar_assets.package = pkg

            constructed = []

            def tracking_cuda_backend(*args, **kwargs):
                constructed.append((args, kwargs))
                reader = CudaNar()
                reader.net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])
                return reader

            fake_torch = SimpleNamespace(
                __version__='2.5.0',
                version=SimpleNamespace(cuda='12.4', hip=None),
                cuda=SimpleNamespace(
                    is_available=lambda: True,
                    get_device_name=lambda index: f'Fake GPU {index}',
                    synchronize=lambda *_args: None,
                ),
                inference_mode=contextlib.nullcontext,
            )

            with (
                mock.patch.dict(sys.modules, {**modules, 'torch': fake_torch}),
                mock.patch.object(sys, 'path', [str(outside), *sys.path]),
            ):
                importlib.invalidate_caches()
                mod = importlib.import_module(pkg + '.backends.cuda')
                mod.CudaBackend = tracking_cuda_backend
                mod_file = Path(mod.__file__).resolve()
                self.assertTrue(mod_file.is_relative_to(outside))
                self.assertFalse(mod_file.is_relative_to(pinned))

                with self.assertRaises(ValueError) as ctx:
                    ocr_catalog.native_backend(nar_assets, 0)
                self.assertIs(type(ctx.exception), ValueError)
                self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                self.assertIn('outside pinned folder', str(ctx.exception))
                self.assertEqual(constructed, [])

                ort = _ProfilingFakeOrt(
                    ['DmlExecutionProvider', 'CPUExecutionProvider'],
                    lambda _provider, _opts: NarSession(),
                )
                hw = {
                    'adapters': [dml_adapter],
                    'cudaDevices': [cuda_device],
                    'providers': ort.get_available_providers(),
                    'notes': [],
                }
                with self.assertRaises(ValueError) as ctx:
                    ocr_backend.open_ocr(nar_assets, 'auto', ort, pinned / 'open-auto', hardware=hw)
                self.assertIs(type(ctx.exception), ValueError)
                self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                self.assertIn('outside pinned folder', str(ctx.exception))
                self.assertEqual(constructed, [])
                self.assertEqual(ort.opened_providers, [])


if __name__ == '__main__':
    unittest.main()
