import base64
import contextlib
import http.client
import io
import json
import os
import runpy
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest import mock

import numpy as np
from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
if 'service' not in sys.modules:  # read once, by whichever test imports it first
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret'

import asset_paths
import ctd_service
from ocr_device_selection import BackendUnavailable, DeviceCandidate, DeviceEngine, DeviceState
import ocr_gpu_helpers
import restorer
import restorer_backend
from restorer import GpuLost, Restorer
from restorer_backend import LamaBackend, WINDOW, windows
import service


CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
DML_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:00000000:00000001')


def _make_ort(run_fn):
    class _FakeSession:
        def get_providers(self):
            return ['CPUExecutionProvider']

        def disable_fallback(self):
            pass

        def run(self, output_names, feeds):
            return run_fn(output_names, feeds)

    return SimpleNamespace(
        SessionOptions=SimpleNamespace,
        ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
        get_available_providers=lambda: ['CPUExecutionProvider'],
        GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
        InferenceSession=lambda *args, **kwargs: _FakeSession(),
    )


def _opened(run_fn):
    """A CPU backend with a session already open."""
    ort = _make_ort(run_fn)
    backend = LamaBackend(b'graph', CPU_CANDIDATE, ort, 'output')
    backend.session = ort.InferenceSession()
    return backend


def _new_backend(candidate, run_fn):
    backend = LamaBackend.__new__(LamaBackend)
    backend.candidate = candidate
    backend.run = run_fn
    return backend


def _two_group_page():
    image = Image.new('RGB', (160, 100), (200, 200, 200))
    probability = np.zeros((100, 160), np.uint8)
    probability[10:30, 10:30] = 255
    probability[10:30, 110:130] = 255
    regions = [
        {
            'id': 'r1',
            'box': [62.5, 100.0, 125.0, 200.0],
            'textLines': [{'id': 'l1', 'polygon': [[62.5, 100.0], [187.5, 100.0], [187.5, 300.0], [62.5, 300.0]]}],
        },
        {
            'id': 'r2',
            'box': [687.5, 100.0, 125.0, 200.0],
            'textLines': [{'id': 'l2', 'polygon': [[687.5, 100.0], [812.5, 100.0], [812.5, 300.0], [687.5, 300.0]]}],
        },
    ]
    return image, probability, regions


class _StubBackend:
    def __init__(self, candidate, predict_fn):
        self.candidate = candidate
        self._predict_fn = predict_fn
        self.closed = False

    def predict(self, pixels, mask):
        return self._predict_fn(pixels, mask)

    def close(self):
        self.closed = True


def _info(device, candidate, fallback_reason=None):
    return {
        'model': 'lama',
        'requestedDevice': device,
        'selected': candidate.as_dict(),
        'fallbacks': [],
        'fallbackToCPU': candidate.backend == 'cpu' and device == 'auto',
        'fallbackReason': fallback_reason,
    }


class WindowsTests(unittest.TestCase):
    def test_window_constant_is_512(self):
        self.assertEqual(WINDOW, 512)

    def test_windows_length_1_and_512(self):
        self.assertEqual(windows(1), [(0, 1)])
        self.assertEqual(windows(512), [(0, 512)])

    def test_windows_length_513_and_768(self):
        self.assertEqual(windows(513), [(0, 512), (1, 513)])
        self.assertEqual(windows(768), [(0, 512), (256, 768)])

    def test_windows_outside_1_to_768_raises_value_error(self):
        for bad in (0, -1, 769):
            with self.assertRaises(ValueError):
                windows(bad)


class LamaBackendTests(unittest.TestCase):
    def test_rejects_non_cpu_or_directml_candidate(self):
        bad = DeviceCandidate('cuda-native', 0, 'nvidia', 'RTX', 'cuda:0')
        ort = _make_ort(lambda names, feeds: [feeds['image']])
        with self.assertRaises(ValueError):
            LamaBackend(b'graph', bad, ort, 'output')

    def test_run_returns_float32_output(self):
        backend = _opened(lambda names, feeds: [np.full((1, 3, 8, 8), 0.5, np.float32)])
        image = np.zeros((1, 3, 8, 8), np.float32)
        mask = np.zeros((1, 1, 8, 8), np.float32)
        out = backend.run(image, mask)
        self.assertEqual(out.dtype, np.float32)
        self.assertEqual(out.shape, (1, 3, 8, 8))
        self.assertTrue(np.all(out == 0.5))

    def test_run_raises_backend_unavailable_on_ort_error(self):
        def fail(names, feeds):
            raise RuntimeError('ort failure')

        backend = _opened(fail)
        image = np.zeros((1, 3, 8, 8), np.float32)
        mask = np.zeros((1, 1, 8, 8), np.float32)
        with self.assertRaises(BackendUnavailable):
            backend.run(image, mask)

    def test_run_raises_backend_unavailable_on_wrong_shape(self):
        backend = _opened(lambda names, feeds: [np.zeros((1, 3, 8, 9), np.float32)])
        image = np.zeros((1, 3, 8, 8), np.float32)
        mask = np.zeros((1, 1, 8, 8), np.float32)
        with self.assertRaises(BackendUnavailable):
            backend.run(image, mask)

    def test_run_raises_backend_unavailable_on_nan_or_inf(self):
        for bad_val in (np.nan, np.inf):
            bad_out = np.zeros((1, 3, 8, 8), np.float32)
            bad_out[0, 0, 0, 0] = bad_val
            backend = _opened(lambda n, f: [bad_out])
            image = np.zeros((1, 3, 8, 8), np.float32)
            mask = np.zeros((1, 1, 8, 8), np.float32)
            with self.assertRaises(BackendUnavailable):
                backend.run(image, mask)

    def test_cpu_predict_pads_to_multiple_of_8_and_runs_once(self):
        seen_shapes = []
        seen_masks_all_ones = []

        def fake_run(image, mask):
            seen_shapes.append((image.shape, mask.shape))
            seen_masks_all_ones.append(bool(np.all(mask == 1.0)))
            return image

        backend = _new_backend(CPU_CANDIDATE, fake_run)
        pixels = np.arange(10 * 13 * 3, dtype=np.uint8).reshape(10, 13, 3)
        mask = np.ones((10, 13), np.uint8)
        out = backend.predict(pixels, mask)
        self.assertEqual(seen_shapes, [((1, 3, 16, 16), (1, 1, 16, 16))])
        self.assertEqual(seen_masks_all_ones, [True])
        self.assertEqual(out.dtype, np.uint8)
        self.assertEqual(out.shape, (10, 13, 3))
        self.assertTrue(np.array_equal(out, pixels))

    def test_padded_mask_mirrors_pixels_for_cpu_and_directml(self):
        for candidate, (h, w), expected_shape in (
            (CPU_CANDIDATE, (10, 13), (1, 3, 16, 16)),
            (DML_CANDIDATE, (60, 64), (1, 3, 512, 512)),
        ):
            seen = []

            def fake_run(image, mask):
                seen.append((image.shape, mask.shape))
                self.assertTrue(np.all(mask[0, 0][image[0, 0] == 0.0] == 1.0))
                self.assertTrue(np.all(mask[0, 0][image[0, 0] == 1.0] == 0.0))
                return image

            backend = _new_backend(candidate, fake_run)
            mask = np.zeros((h, w), np.uint8)
            mask[2:5, 3:7] = 1
            mask[h - 3:, w - 4:] = 1
            pixels = np.full((h, w, 3), 255, np.uint8)
            pixels[mask == 1] = 0
            backend.predict(pixels, mask)
            self.assertEqual(seen, [(expected_shape, (1, 1, expected_shape[2], expected_shape[3]))])

    def test_cpu_predict_1x1_pads_to_8x8(self):
        seen_shapes = []

        def fake_run(image, mask):
            seen_shapes.append(image.shape)
            return image

        backend = _new_backend(CPU_CANDIDATE, fake_run)
        pixels = np.array([[[42, 100, 200]]], dtype=np.uint8)
        mask = np.array([[1]], dtype=np.uint8)
        out = backend.predict(pixels, mask)
        self.assertEqual(seen_shapes, [(1, 3, 8, 8)])
        self.assertTrue(np.array_equal(out, pixels))

    def test_cpu_predict_clips_values_to_0_255(self):
        def fake_run(image, mask):
            out = np.full_like(image, 1.5)
            out[0, :, 0, 0] = -0.5
            return out

        backend = _new_backend(CPU_CANDIDATE, fake_run)
        pixels = np.zeros((8, 8, 3), np.uint8)
        mask = np.ones((8, 8), np.uint8)
        out = backend.predict(pixels, mask)
        self.assertEqual(tuple(out[0, 0]), (0, 0, 0))
        self.assertEqual(tuple(out[0, 1]), (255, 255, 255))

    def test_directml_predict_runs_only_windows_with_nonzero_mask(self):
        calls = []

        def fake_run(image, mask):
            calls.append((image.shape, mask.shape))
            return np.full_like(image, 0.5)

        backend = _new_backend(DML_CANDIDATE, fake_run)
        pixels = np.full((768, 768, 3), 200, np.uint8)
        empty_mask = np.zeros((768, 768), np.uint8)
        out_empty = backend.predict(pixels, empty_mask)
        self.assertEqual(calls, [])
        self.assertTrue(np.array_equal(out_empty, pixels))

        one_window_mask = np.zeros((768, 768), np.uint8)
        one_window_mask[0:10, 0:10] = 1
        out_one = backend.predict(pixels, one_window_mask)
        self.assertEqual(calls, [((1, 3, 512, 512), (1, 1, 512, 512))])
        self.assertEqual(tuple(out_one[600, 600]), (200, 200, 200))

    def test_directml_predict_513_and_768_identity_roundtrip(self):
        for size in (513, 768):
            calls = []

            def fake_run(image, mask):
                calls.append(image.shape)
                return image

            backend = _new_backend(DML_CANDIDATE, fake_run)
            rng = np.random.default_rng(size)
            pixels = rng.integers(10, 245, size=(size, size, 3), dtype=np.uint8)
            mask = np.ones((size, size), np.uint8)
            out = backend.predict(pixels, mask)
            self.assertEqual(len(calls), 4)
            self.assertTrue(all(shape == (1, 3, 512, 512) for shape in calls))
            diff = np.abs(out.astype(np.int16) - pixels.astype(np.int16)).max()
            self.assertLessEqual(int(diff), 1)

    def test_directml_predict_overlap_blends_smoothly(self):
        values = [0.0, 1.0]

        def fake_run(image, mask):
            val = values.pop(0)
            return np.full_like(image, val)

        backend = _new_backend(DML_CANDIDATE, fake_run)
        pixels = np.full((512, 513, 3), 128, np.uint8)
        mask = np.ones((512, 513), np.uint8)
        out = backend.predict(pixels, mask)
        self.assertEqual(int(out[0, 0, 0]), 0)
        self.assertEqual(int(out[0, 512, 0]), 255)
        self.assertGreater(int(out[0, 256, 0]), 64)
        self.assertLess(int(out[0, 256, 0]), 192)

    def test_directml_predict_clips_values_to_0_255(self):
        def fake_run(image, mask):
            out = np.full_like(image, 2.0)
            out[0, :, 0, 0] = -1.0
            return out

        backend = _new_backend(DML_CANDIDATE, fake_run)
        pixels = np.zeros((16, 16, 3), np.uint8)
        mask = np.ones((16, 16), np.uint8)
        out = backend.predict(pixels, mask)
        self.assertEqual(tuple(out[0, 0]), (0, 0, 0))
        self.assertEqual(tuple(out[0, 1]), (255, 255, 255))

    def test_predict_rejects_dimensions_outside_1_to_768(self):
        backend = _new_backend(CPU_CANDIDATE, lambda image, mask: image)
        for h, w in ((0, 8), (8, 0), (769, 8), (8, 769)):
            pixels = np.zeros((h, w, 3), np.uint8)
            mask = np.zeros((h, w), np.uint8)
            with self.assertRaises(ValueError):
                backend.predict(pixels, mask)

    def test_preflight_and_idempotent_close(self):
        backend = LamaBackend(
            b'graph',
            CPU_CANDIDATE,
            _make_ort(lambda names, feeds: [feeds['image']]),
            'output',
        )
        backend.preflight()
        self.assertIsNotNone(backend.session)
        backend.close()
        self.assertIsNone(backend.session)
        backend.close()
        self.assertIsNone(backend.session)

        bad = LamaBackend(
            b'graph',
            CPU_CANDIDATE,
            _make_ort(lambda names, feeds: (_ for _ in ()).throw(RuntimeError('fail'))),
            'output',
        )
        with self.assertRaises(BackendUnavailable):
            bad.preflight()


    def test_any_error_while_a_device_is_tried_leaves_it_for_the_next_one(self):
        # A disk error in the GPU's diagnostics folder is not an ONNX Runtime error.
        with tempfile.NamedTemporaryFile() as taken:
            backend = LamaBackend(b'graph', DML_CANDIDATE, _make_ort(lambda n, f: [f['image']]), taken.name)
            with self.assertRaises(BackendUnavailable):
                backend.preflight()

    def test_directml_preflight_requires_gpu_provider_observed_and_deletes_profile(self):
        class _FakeGpuSession:
            def run(self, output_names, feeds):
                return [feeds['image']]

        with tempfile.TemporaryDirectory() as tmpdir:
            profile_bad = Path(tmpdir) / 'preflight_bad.json'
            profile_bad.write_text('{}', encoding='utf-8')
            with (
                mock.patch.object(ocr_gpu_helpers, 'create_session', return_value=_FakeGpuSession()),
                mock.patch.object(
                    ocr_gpu_helpers, 'finish_profile', return_value=(profile_bad, {'execution': 'mixed'})
                ),
            ):
                backend = LamaBackend(b'graph', DML_CANDIDATE, SimpleNamespace(), tmpdir)
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()

            profile_ok = Path(tmpdir) / 'preflight_ok.json'
            profile_ok.write_text('{}', encoding='utf-8')
            with (
                mock.patch.object(ocr_gpu_helpers, 'create_session', return_value=_FakeGpuSession()),
                mock.patch.object(
                    ocr_gpu_helpers,
                    'finish_profile',
                    return_value=(profile_ok, {'execution': 'gpu-provider-observed'}),
                ),
            ):
                backend = LamaBackend(b'graph', DML_CANDIDATE, SimpleNamespace(), tmpdir)
                backend.preflight()
                self.assertFalse(profile_ok.exists())

    def test_cpu_preflight_rejects_non_grey_output(self):
        for fill_value in (0.0, 1.0):
            with tempfile.TemporaryDirectory() as tmpdir:
                backend = LamaBackend(
                    b'graph',
                    CPU_CANDIDATE,
                    _make_ort(lambda names, feeds, v=fill_value: [np.full_like(feeds['image'], v)]),
                    tmpdir,
                )
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()

    def test_open_backend_auto_falls_back_to_cpu_when_dxgi_raises_oserror(self):
        fake_ort = _make_ort(lambda names, feeds: [feeds['image']])
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.dict(sys.modules, {'onnxruntime': fake_ort}),
            mock.patch.object(ocr_gpu_helpers, 'dxgi_adapters', side_effect=OSError('dxgi unavailable')),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            backend, info = restorer_backend.open_backend(lambda: b'graph', 'auto', tmpdir)
            try:
                self.assertEqual(backend.candidate.backend, 'cpu')
                self.assertEqual(info['selected']['backend'], 'cpu')
            finally:
                backend.close()

    def test_open_backend_cpu_never_calls_dxgi_adapters(self):
        fake_ort = _make_ort(lambda names, feeds: [feeds['image']])
        mock_dxgi = mock.MagicMock()
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.dict(sys.modules, {'onnxruntime': fake_ort}),
            mock.patch.object(ocr_gpu_helpers, 'dxgi_adapters', mock_dxgi),
        ):
            backend, info = restorer_backend.open_backend(lambda: b'graph', 'cpu', tmpdir)
            try:
                mock_dxgi.assert_not_called()
                self.assertEqual(backend.candidate.backend, 'cpu')
                self.assertEqual(info['selected']['backend'], 'cpu')
            finally:
                backend.close()

    def test_open_backend_auto_logs_failed_adapter_name_and_reason_and_returns_cpu(self):
        class _FakeSessionOptions:
            def add_free_dimension_override_by_name(self, name, value):
                pass

            def add_session_config_entry(self, key, value):
                pass

        class _FakeCpuSession:
            def get_providers(self):
                return ['CPUExecutionProvider']

            def disable_fallback(self):
                pass

            def run(self, output_names, feeds):
                return [feeds['image']]

        def _fake_inference_session(source, sess_options=None, providers=None):
            if providers and isinstance(providers[0], tuple) and providers[0][0] == 'DmlExecutionProvider':
                raise RuntimeError('dml init failed')
            return _FakeCpuSession()

        fake_ort = SimpleNamespace(
            SessionOptions=_FakeSessionOptions,
            ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
            get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'],
            GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
            InferenceSession=_fake_inference_session,
        )
        adapter = {
            'index': 0,
            'name': 'AdapterX',
            'vendorId': 0x8086,
            'vendor': 'intel',
            'deviceId': 1,
            'luid': '00000000:00000001',
            'software': False,
            'dedicatedVideoBytes': 1 << 30,
            'sharedSystemBytes': 0,
        }
        stderr = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.dict(sys.modules, {'onnxruntime': fake_ort}),
            mock.patch.object(ocr_gpu_helpers, 'dxgi_adapters', return_value=[adapter]),
            contextlib.redirect_stderr(stderr),
        ):
            engine = DeviceEngine(
                'Restoration', 'auto', lambda device: restorer_backend.open_backend(lambda: b'graph', device, tmpdir)
            )
            engine.close()
            self.assertEqual(engine.state.backend.candidate.backend, 'cpu')
            self.assertEqual(engine.state.info['selected']['backend'], 'cpu')
        logged = stderr.getvalue()
        self.assertIn('AdapterX', logged)
        self.assertIn('dml init failed', logged)


class RestorerTests(unittest.TestCase):
    def test_no_torch_import_in_restorer_modules(self):
        self.assertFalse(hasattr(restorer, 'torch'))
        self.assertFalse(hasattr(restorer_backend, 'torch'))

    def test_rejects_invalid_device_preference(self):
        for bad in ('cuda', 'rocm', '', None):
            with self.assertRaises(ValueError):
                Restorer(bad)

    def test_restore_returns_execution_metadata_and_clears_outside_mask(self):
        for pref, cand, expected_backend, expected_dev in (
            ('cpu', CPU_CANDIDATE, 'onnxruntime', 'cpu'),
            ('gpu', DML_CANDIDATE, 'directml', 'gpu'),
        ):
            class _R(Restorer):
                def _open(self, device):
                    return _StubBackend(cand, lambda px, m: np.full_like(px, 90)), _info(device, cand)

            r = _R(pref)
            image, probability, regions = _two_group_page()
            res = r.restore(image, probability, regions)
            self.assertEqual(
                res['execution'],
                {
                    'backend': expected_backend,
                    'device': expected_dev,
                    'adapter': cand.as_dict(),
                    'precision': 'float32',
                    'gpuLost': False,
                },
            )
            self.assertEqual(len(res['patches']), 2)
            health = r.health()
            self.assertTrue(health['ready'])
            self.assertIsInstance(health['revision'], str)
            self.assertEqual(health['requestedDevice'], pref)
            self.assertEqual(health['execution'], res['execution'])
            self.assertIsNone(health['fallbackReason'])

    def test_auto_fallback_on_first_group_error_reruns_all_groups_on_cpu(self):
        gpu_calls = []
        cpu_calls = []
        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (gpu_calls.append(1), (_ for _ in ()).throw(BackendUnavailable('dml lost')))[1],
        )
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: (cpu_calls.append(1), px)[1])
        opened = []

        class _R(Restorer):
            def _open(self, device):
                opened.append(device)
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                return cpu_backend, _info(device, CPU_CANDIDATE)

        r = _R('auto')
        image, probability, regions = _two_group_page()
        res = r.restore(image, probability, regions)
        self.assertEqual(opened, ['auto', 'cpu'])
        self.assertTrue(gpu_backend.closed)
        self.assertEqual(len(gpu_calls), 1)
        self.assertEqual(len(cpu_calls), 2)
        self.assertEqual(res['execution']['backend'], 'onnxruntime')
        self.assertEqual(res['execution']['device'], 'cpu')
        self.assertTrue(res['execution']['gpuLost'])
        self.assertTrue(r.health()['fallbackReason'])
        self.assertTrue(r.health()['execution']['gpuLost'])

    def test_auto_fallback_on_later_group_error_reruns_all_groups_on_cpu(self):
        gpu_calls = []
        cpu_calls = []

        def solid(px, color):
            return np.broadcast_to(np.array(color, dtype=np.uint8), px.shape).copy()

        def gpu_predict(px, m):
            gpu_calls.append(1)
            if len(gpu_calls) == 2:
                raise BackendUnavailable('dml lost mid-page')
            return solid(px, (255, 0, 0))

        gpu_backend = _StubBackend(DML_CANDIDATE, gpu_predict)
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: (cpu_calls.append(1), solid(px, (0, 0, 255)))[1])

        class _R(Restorer):
            def _open(self, device):
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                return cpu_backend, _info(device, CPU_CANDIDATE)

        class _RCpuOnly(Restorer):
            def _open(self, device):
                return _StubBackend(CPU_CANDIDATE, lambda px, m: solid(px, (0, 0, 255))), _info(device, CPU_CANDIDATE)

        image, probability, regions = _two_group_page()
        cpu_only_res = _RCpuOnly('cpu').restore(image, probability, regions)

        r = _R('auto')
        res = r.restore(image, probability, regions)
        self.assertTrue(gpu_backend.closed)
        self.assertEqual(len(gpu_calls), 2)
        self.assertEqual(len(cpu_calls), 2)
        self.assertEqual(res['execution']['device'], 'cpu')
        self.assertTrue(res['execution']['gpuLost'])
        self.assertTrue(r.health()['fallbackReason'])
        self.assertEqual(len(res['patches']), 2)
        self.assertEqual([p['box'] for p in res['patches']], [p['box'] for p in cpu_only_res['patches']])
        for patch in res['patches']:
            _, b64 = patch['image'].split(',', 1)
            rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
            opaque = rgba[:, :, 3] > 0
            self.assertTrue(opaque.any())
            self.assertTrue((rgba[opaque, :3] == np.array([0, 0, 255], dtype=np.uint8)).all())
            self.assertTrue((rgba[:, :, 0] == 0).all())

    def test_concurrent_restore_uses_worker_lock_and_health_answers_while_cpu_opens(self):
        gpu_entered = threading.Event()
        gpu_release = threading.Event()
        cpu_entered = threading.Event()
        cpu_release = threading.Event()
        gpu_closes = [0]
        cpu_opens = [0]
        second_open = threading.Event()

        def gpu_predict(px, m):
            gpu_entered.set()
            if not gpu_release.wait(timeout=5.0):
                raise AssertionError('timed out waiting for gpu_release')
            raise BackendUnavailable('dml lost')

        gpu_backend = _StubBackend(DML_CANDIDATE, gpu_predict)
        gpu_backend.close = lambda: gpu_closes.__setitem__(0, gpu_closes[0] + 1)
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: px)

        class _R(Restorer):
            def _open(self, device):
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                cpu_opens[0] += 1
                if cpu_opens[0] == 2:
                    second_open.set()
                cpu_entered.set()
                if not cpu_release.wait(timeout=5.0):
                    raise AssertionError('timed out waiting for cpu_release')
                return cpu_backend, _info(device, CPU_CANDIDATE)

        r = _R('auto')
        image, probability, regions = _two_group_page()
        outcomes = [None, None]
        errors = [None, None]
        t2_started = threading.Event()

        def run_first():
            try:
                outcomes[0] = r.restore(image, probability, regions)
            except BaseException as exc:
                errors[0] = exc

        def run_second():
            try:
                t2_started.set()
                outcomes[1] = r.restore(image, probability, regions)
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
        health_during_open = r.health()
        self.assertFalse(health_during_open['ready'])
        self.assertFalse(second_open.wait(timeout=0.7), 'the second page waits while the CPU opens')
        cpu_release.set()

        t1.join(timeout=5.0)
        t2.join(timeout=5.0)
        self.assertFalse(t1.is_alive())
        self.assertFalse(t2.is_alive())
        self.assertEqual(errors, [None, None])
        self.assertEqual(gpu_closes[0], 1)
        self.assertEqual(cpu_opens[0], 1)
        self.assertEqual(outcomes[0]['execution']['device'], 'cpu')
        self.assertEqual(outcomes[1]['execution']['device'], 'cpu')
        self.assertTrue(outcomes[0]['execution']['gpuLost'])
        self.assertTrue(outcomes[1]['execution']['gpuLost'])

    def test_auto_fallback_keeps_cpu_backend_for_two_pages_in_a_row(self):
        opened = []
        cpu_calls = []
        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (_ for _ in ()).throw(BackendUnavailable('dml lost')),
        )
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: (cpu_calls.append(1), px)[1])

        class _R(Restorer):
            def _open(self, device):
                opened.append(device)
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                return cpu_backend, _info(device, CPU_CANDIDATE)

        r = _R('auto')
        image, probability, regions = _two_group_page()
        res1 = r.restore(image, probability, regions)
        res2 = r.restore(image, probability, regions)
        self.assertEqual(opened, ['auto', 'cpu'])
        self.assertEqual(len(cpu_calls), 4)
        self.assertEqual(res1['execution']['device'], 'cpu')
        self.assertEqual(res2['execution']['device'], 'cpu')

    def test_auto_fallback_retries_cpu_when_cpu_cannot_be_opened_once(self):
        opened = []
        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (_ for _ in ()).throw(BackendUnavailable('dml lost')),
        )
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: px)

        class _R(Restorer):
            def _open(self, device):
                opened.append(device)
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                if opened.count('cpu') == 1:
                    raise BackendUnavailable('cpu busy once')
                return cpu_backend, _info(device, CPU_CANDIDATE)

        r = _R('auto')
        image, probability, regions = _two_group_page()
        with self.assertRaises(BackendUnavailable):
            r.restore(image, probability, regions)
        unready = r.health()
        self.assertFalse(unready['ready'])
        self.assertEqual(
            unready['execution'],
            {'backend': None, 'device': 'cpu', 'adapter': None, 'precision': 'float32', 'gpuLost': True},
        )
        res = r.restore(image, probability, regions)
        self.assertEqual(opened, ['auto', 'cpu', 'cpu'])
        self.assertEqual(res['execution']['device'], 'cpu')
        self.assertTrue(res['execution']['gpuLost'])
        self.assertTrue(r.health()['ready'])
        self.assertTrue(r.health()['fallbackReason'])

    def test_gpu_device_raises_gpu_lost_without_cpu_fallback(self):
        self.assertTrue(issubclass(GpuLost, RuntimeError))
        opened = []
        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (_ for _ in ()).throw(BackendUnavailable('dml lost')),
        )

        class _R(Restorer):
            def _open(self, device):
                opened.append(device)
                return gpu_backend, _info(device, DML_CANDIDATE)

        r = _R('gpu')
        image, probability, regions = _two_group_page()
        with self.assertRaises(GpuLost):
            r.restore(image, probability, regions)
        self.assertEqual(opened, ['gpu'])

    def test_restore_clears_rgb_of_transparent_pixels_inside_patch_box(self):
        class _R(Restorer):
            def _open(self, device):
                return _StubBackend(CPU_CANDIDATE, lambda px, m: np.full_like(px, 240)), _info(device, CPU_CANDIDATE)

        image = Image.new('RGB', (160, 100), (200, 150, 100))
        probability = np.zeros((100, 160), np.uint8)
        # L-shaped glyph so its bounding box contains transparent pixels in the top-right corner.
        probability[10:40, 10:15] = 255
        probability[35:40, 10:40] = 255
        regions = [{
            'id': 'r1',
            'box': [50.0, 80.0, 250.0, 370.0],
            'textLines': [{'id': 'l1', 'polygon': [[50.0, 80.0], [300.0, 80.0], [300.0, 450.0], [50.0, 450.0]]}],
        }]

        res = _R('cpu').restore(image, probability, regions)
        self.assertGreaterEqual(len(res['patches']), 1)
        for patch in res['patches']:
            _, b64 = patch['image'].split(',', 1)
            rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
            transparent = rgba[:, :, 3] == 0
            self.assertTrue(transparent.any())
            self.assertTrue((rgba[transparent, :3] == 0).all())

    def test_restorer_holds_engine_and_drops_old_attributes(self):
        class _R(Restorer):
            def _open(self, device):
                return _StubBackend(CPU_CANDIDATE, lambda px, m: px), _info(device, CPU_CANDIDATE)

        r = _R('cpu')
        self.assertTrue(hasattr(r, 'engine'))
        for old in ('backend', 'execution', 'fallback_reason', '_use_cpu'):
            self.assertFalse(hasattr(r, old), old)

    def test_keep_only_page_returns_no_patches_and_opens_cpu_after_double_failure(self):
        opened = []
        fail_cpu = [True]
        gpu_backend = _StubBackend(
            DML_CANDIDATE,
            lambda px, m: (_ for _ in ()).throw(BackendUnavailable('dml lost')),
        )
        cpu_backend = _StubBackend(CPU_CANDIDATE, lambda px, m: px)

        class _R(Restorer):
            def _open(self, device):
                opened.append(device)
                if device == 'auto':
                    return gpu_backend, _info(device, DML_CANDIDATE)
                if fail_cpu[0]:
                    raise BackendUnavailable('cpu busy')
                return cpu_backend, _info(device, CPU_CANDIDATE)

        r = _R('auto')
        image, probability, regions = _two_group_page()
        # First, cause a double failure so engine.state.backend becomes None
        with self.assertRaises(BackendUnavailable):
            r.restore(image, probability, regions)
        self.assertEqual(r.engine.state, DeviceState(None, None, True))

        # Keep-only page while backend is None and CPU still fails -> BackendUnavailable
        with self.assertRaises(BackendUnavailable):
            r.restore(image, probability, regions, keep=regions)

        # Now CPU can open -> keep-only page opens CPU and returns no patches with CPU execution
        fail_cpu[0] = False
        res = r.restore(image, probability, regions, keep=regions)
        self.assertEqual(res['patches'], [])
        self.assertEqual(res['execution']['device'], 'cpu')
        self.assertEqual(res['execution']['backend'], 'onnxruntime')
        self.assertTrue(res['execution']['gpuLost'])
        self.assertIs(r.engine.state.backend, cpu_backend)


class CTDServiceRestorerTests(unittest.TestCase):
    def _restore_payload(self):
        img_buf = io.BytesIO()
        Image.new('RGB', (16, 16), (255, 255, 255)).save(img_buf, format='PNG')
        mask_buf = io.BytesIO()
        Image.new('L', (16, 16), 255).save(mask_buf, format='PNG')
        return json.dumps({
            'contractVersion': '1',
            'image': 'data:image/png;base64,' + base64.b64encode(img_buf.getvalue()).decode('ascii'),
            'mask': base64.b64encode(mask_buf.getvalue()).decode('ascii'),
            'regions': [{
                'id': 'r1',
                'box': [0.0, 0.0, 1000.0, 1000.0],
                'textLines': [{'id': 'l1', 'polygon': [[100.0, 100.0], [900.0, 100.0], [900.0, 900.0], [100.0, 900.0]]}],
            }],
        }).encode('utf-8')

    def _post_restore(self, port, secret, body):
        conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
        try:
            conn.request(
                'POST',
                '/restore',
                body=body,
                headers={
                    'Content-Type': 'application/json',
                    'Content-Length': str(len(body)),
                    service.SECRET_HEADER: secret,
                },
            )
            resp = conn.getresponse()
            return resp.status, json.loads(resp.read().decode('utf-8'))
        finally:
            conn.close()

    def test_ctd_handler_restore_returns_gpu_lost_error_and_hides_other_exceptions(self):
        secret_text = 's' * 32
        body = self._restore_payload()
        server = service.WorkerServer(('127.0.0.1', 0), ctd_service.CTDHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            port = server.server_address[1]
            with mock.patch.object(service, 'WORKER_SECRET', secret_text.encode('ascii')):
                gpu_lost_restorer = SimpleNamespace(
                    restore=mock.MagicMock(side_effect=GpuLost('restorer-gpu-failed'))
                )
                with mock.patch.object(ctd_service.CTDHandler, 'restorer', gpu_lost_restorer):
                    status, data = self._post_restore(port, secret_text, body)
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'restorer-gpu-failed'})

                boom_restorer = SimpleNamespace(
                    restore=mock.MagicMock(side_effect=RuntimeError('internal-secret-boom'))
                )
                with mock.patch.object(ctd_service.CTDHandler, 'restorer', boom_restorer):
                    status, data = self._post_restore(port, secret_text, body)
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'Detector inference failed. Check its local runtime.'})
                self.assertNotIn('internal-secret-boom', data['error'])
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_ctd_service_main_restorer_cpu_passes_cpu_to_restorer(self):
        sentinel_restorer = object()
        mock_restorer_cls = mock.MagicMock(return_value=sentinel_restorer)
        captured = {}

        class _StubServer:
            def __init__(self, addr, handler_cls):
                captured['addr'] = addr
                captured['handler_cls'] = handler_cls

            def serve_forever(self):
                captured['served'] = True

        orig_handler_reader = service.Handler.reader
        orig_ctd_restorer = ctd_service.CTDHandler.restorer
        orig_ctd_reader = ctd_service.CTDHandler.reader
        script_path = str(Path(__file__).resolve().parents[1] / 'reader' / 'ctd_service.py')
        try:
            with tempfile.TemporaryDirectory() as tmpdir:
                fake_model = Path(tmpdir) / 'lama.onnx'
                fake_model.write_bytes(b'x')
                with (
                    mock.patch.object(
                        sys,
                        'argv',
                        ['ctd_service.py', '--port', '0', '--component', 'restorer', '--restorer-device', 'cpu'],
                    ),
                    mock.patch.object(service, 'WORKER_SECRET', b's' * 32),
                    mock.patch.object(restorer, 'Restorer', mock_restorer_cls),
                    mock.patch.object(asset_paths, 'restorer_path', return_value=fake_model),
                    mock.patch.object(service, 'WorkerServer', _StubServer),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    runpy.run_path(script_path, run_name='__main__')
        finally:
            service.Handler.reader = orig_handler_reader
            ctd_service.CTDHandler.restorer = orig_ctd_restorer
            ctd_service.CTDHandler.reader = orig_ctd_reader

        mock_restorer_cls.assert_called_once_with('cpu')
        self.assertTrue(captured.get('served'))
        self.assertIs(captured['handler_cls'].restorer, sentinel_restorer)


if __name__ == '__main__':
    unittest.main()
