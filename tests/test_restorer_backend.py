import base64
import contextlib
import gc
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
import weakref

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
from restorer import Restorer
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


def _make_preflight_ort(candidate, run_fn, profile_path, counts=None):
    provider = 'DmlExecutionProvider' if candidate.backend == 'directml' else 'CPUExecutionProvider'

    class _Opts:
        def add_free_dimension_override_by_name(self, name, value):
            pass

        def add_session_config_entry(self, key, value):
            pass

    class _Session:
        def get_providers(self):
            return [provider]

        def disable_fallback(self):
            pass

        def run(self, output_names, feeds):
            return run_fn(output_names, feeds)

        def end_profiling(self):
            if counts is not None:
                counts['profiles'] = counts.get('profiles', 0) + 1
            events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': provider}}]
            profile_path.write_text(json.dumps(events), encoding='utf-8')
            return str(profile_path)

    def _create_session(*args, **kwargs):
        if counts is not None:
            counts['sessions'] = counts.get('sessions', 0) + 1
        return _Session()

    return SimpleNamespace(
        SessionOptions=_Opts,
        ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
        get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'],
        GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
        InferenceSession=_create_session,
    )


def _decode_patch(patch):
    _, b64 = patch['image'].split(',', 1)
    return np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))


def _is_grey_probe(feeds):
    mask = feeds['mask'][0, 0] > 0.5
    if not mask.any() or mask.all():
        return False
    outside = feeds['image'][0][:, ~mask]
    return bool(np.abs(outside - 128.0 / 255.0).max() <= 1.0 / 255.0)


def _two_tone_two_group_page():
    width, height = 400, 120
    arr = np.empty((height, width, 3), dtype=np.uint8)
    arr[:, :200] = (220, 180, 140)
    arr[:, 200:] = (100, 160, 220)
    arr[20:40, 20:40] = (30, 30, 30)
    arr[40:60, 320:340] = (30, 30, 30)
    probability = np.zeros((height, width), dtype=np.uint8)
    probability[20:40, 20:40] = 255
    probability[40:60, 320:340] = 255
    regions = [
        {
            'id': 'r1',
            'box': [50.0, 20.0 / height * 1000.0, 50.0, 20.0 / height * 1000.0],
            'textLines': [{'id': 'l1', 'polygon': [
                [50.0, 20.0 / height * 1000.0],
                [100.0, 20.0 / height * 1000.0],
                [100.0, 40.0 / height * 1000.0],
                [50.0, 40.0 / height * 1000.0],
            ]}],
        },
        {
            'id': 'r2',
            'box': [800.0, 40.0 / height * 1000.0, 50.0, 20.0 / height * 1000.0],
            'textLines': [{'id': 'l2', 'polygon': [
                [800.0, 40.0 / height * 1000.0],
                [850.0, 40.0 / height * 1000.0],
                [850.0, 60.0 / height * 1000.0],
                [800.0, 60.0 / height * 1000.0],
            ]}],
        },
    ]
    return Image.fromarray(arr), probability, regions


def _grey_inside(_names, feeds):
    """What the model makes of the known grey picture: the outside untouched, the masked square grey."""
    return [np.where(feeds['mask'] > 0.5, np.float32(128 / 255), feeds['image']).astype(np.float32)]


class _StubBackend:
    def __init__(self, candidate, predict_fn):
        self.candidate = candidate
        self._predict_fn = predict_fn
        self.closed = False

    def predict(self, pixels, mask):
        return self._predict_fn(pixels, mask)

    def confirm(self):
        pass  # Nothing here paints black by mistake.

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
        mask = np.ones((1, 1, 8, 8), np.float32)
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

    def test_run_refuses_wrong_channels_missing_batch_or_height_width_off_by_8_on_gpu_and_cpu(self):
        image = np.linspace(0.1, 0.9, 1 * 3 * 16 * 24, dtype=np.float32).reshape(1, 3, 16, 24)
        mask = np.zeros((1, 1, 16, 24), dtype=np.float32)
        bad_shapes = (
            ('one_channel', lambda img: img[:, :1, :, :]),
            ('missing_batch', lambda img: img[0]),
            ('height_minus_8', lambda img: img[:, :, :-8, :]),
            ('height_plus_8', lambda img: np.pad(img, ((0, 0), (0, 0), (0, 8), (0, 0)))),
            ('width_minus_8', lambda img: img[:, :, :, :-8]),
            ('width_plus_8', lambda img: np.pad(img, ((0, 0), (0, 0), (0, 0), (0, 8)))),
        )
        for candidate in (CPU_CANDIDATE, DML_CANDIDATE):
            ort_ok = _make_ort(lambda _n, feeds: [feeds['image'].copy()])
            ok_backend = LamaBackend(b'graph', candidate, ort_ok, 'output')
            ok_backend.session = ort_ok.InferenceSession()
            self.assertTrue(np.array_equal(ok_backend.run(image, mask), image))

            for label, reshape in bad_shapes:
                with self.subTest(backend=candidate.backend, shape=label):
                    ort = _make_ort(lambda _n, feeds, fn=reshape: [fn(feeds['image'])])
                    backend = LamaBackend(b'graph', candidate, ort, 'output')
                    backend.session = ort.InferenceSession()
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

    def test_run_raises_backend_unavailable_for_nan_in_any_channel_or_corner(self):
        h, w = 16, 12
        image = np.full((1, 3, h, w), 0.5, dtype=np.float32)
        mask = np.zeros((1, 1, h, w), dtype=np.float32)

        ok_backend = _opened(lambda _n, feeds: [feeds['image'].copy()])
        self.assertTrue(np.array_equal(ok_backend.run(image, mask), image))

        for channel in (0, 1, 2):
            for row, col in ((0, 0), (0, w - 1), (h - 1, 0), (h - 1, w - 1)):
                with self.subTest(channel=channel, row=row, col=col):
                    def inject_nan(_n, feeds, ch=channel, r=row, c=col):
                        out = feeds['image'].copy()
                        out[0, ch, r, c] = np.nan
                        return [out]

                    backend = _opened(inject_nan)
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

    def test_cpu_predict_nonsquare_crops_preserve_size_mask_and_pad_to_multiples_of_8(self):
        green = np.array([0, 255, 0], dtype=np.uint8)
        for height, width in ((120, 400), (400, 120), (121, 397)):
            with self.subTest(size=(height, width)):
                seen_shapes = []

                def paint_masked(_names, feeds):
                    seen_shapes.append((feeds['image'].shape, feeds['mask'].shape))
                    out = feeds['image'].copy()
                    masked = feeds['mask'][0, 0] > 0.5
                    out[0, 0, masked] = 0.0
                    out[0, 1, masked] = 1.0
                    out[0, 2, masked] = 0.0
                    return [out]

                backend = _opened(paint_masked)
                rows = (np.arange(height) % 180 + 30).astype(np.uint8)[:, None]
                cols = (np.arange(width) % 180 + 30).astype(np.uint8)[None, :]
                pixels = np.stack([
                    rows.repeat(width, axis=1),
                    cols.repeat(height, axis=0),
                    np.full((height, width), 160, dtype=np.uint8),
                ], axis=-1)
                mask = np.zeros((height, width), dtype=np.uint8)
                mask[10:25, 15:35] = 1
                mask[height - 20:height - 5, width - 30:width - 10] = 1

                out = backend.predict(pixels, mask)

                self.assertEqual(out.shape, (height, width, 3))
                self.assertEqual(out.dtype, np.uint8)
                self.assertTrue(np.all(out[mask > 0] == green))
                self.assertTrue(np.array_equal(out[mask == 0], pixels[mask == 0]))
                self.assertEqual(len(seen_shapes), 1)
                img_shape, mask_shape = seen_shapes[0]
                self.assertEqual(img_shape[:2], (1, 3))
                self.assertEqual(mask_shape, (1, 1, img_shape[2], img_shape[3]))
                self.assertEqual(img_shape[2] % 8, 0)
                self.assertEqual(img_shape[3] % 8, 0)
                self.assertGreaterEqual(img_shape[2], height)
                self.assertGreaterEqual(img_shape[3], width)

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

    def test_directml_overlap_seam_transitions_gradually_over_60_to_68_pixels(self):
        def paint_window_by_brightness(_names, feeds):
            level = 0.0 if float(feeds['image'].mean()) < 0.5 else 1.0
            return [np.full_like(feeds['image'], level)]

        for orientation, height, width in (('wide', 64, 768), ('high', 768, 64)):
            with self.subTest(orientation=orientation):
                ort = _make_ort(paint_window_by_brightness)
                backend = LamaBackend(b'graph', DML_CANDIDATE, ort, 'output')
                backend.session = ort.InferenceSession()

                pixels = np.full((height, width, 3), 128, dtype=np.uint8)
                if width == 768:
                    pixels[:, :256] = 0
                    pixels[:, 512:] = 255
                else:
                    pixels[:256, :] = 0
                    pixels[512:, :] = 255
                mask = np.ones((height, width), dtype=np.uint8)

                out = backend.predict(pixels, mask)
                self.assertEqual(out.shape, (height, width, 3))

                profile = out[height // 2, :, 0].astype(int) if width == 768 else out[:, width // 2, 0].astype(int)
                self.assertEqual(int(profile[0]), 0)
                self.assertEqual(int(profile[-1]), 255)
                diffs = np.diff(profile)
                self.assertTrue((diffs >= 0).all())
                self.assertLessEqual(int(np.abs(diffs).max()), 8)

                transition = np.flatnonzero((profile > 0) & (profile < 255))
                self.assertGreater(len(transition), 0)
                span = int(transition[-1] - transition[0] + 1)
                self.assertGreaterEqual(span, 60)
                self.assertLessEqual(span, 68)
                self.assertEqual(len(transition), span)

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

    def test_single_masked_pixel_anywhere_is_redrawn_and_only_that_pixel(self):
        green = np.array([0, 255, 0], dtype=np.uint8)
        background = np.array([255, 0, 255], dtype=np.uint8)

        def paint_masked_green(_names, feeds):
            out = feeds['image'].copy()
            masked = feeds['mask'][0, 0] > 0.5
            out[0, 0, masked] = 0.0
            out[0, 1, masked] = 1.0
            out[0, 2, masked] = 0.0
            return [out]

        for candidate in (DML_CANDIDATE, CPU_CANDIDATE):
            ort = _make_ort(paint_masked_green)
            backend = LamaBackend(b'graph', candidate, ort, 'output')
            backend.session = ort.InferenceSession()
            for side in (512, 700):
                pixels = np.broadcast_to(background, (side, side, 3)).copy()
                for row, col in ((0, 0), (side // 2, side // 2), (side - 1, side - 1)):
                    with self.subTest(backend=candidate.backend, side=side, pixel=(row, col)):
                        mask = np.zeros((side, side), dtype=np.uint8)
                        mask[row, col] = 1
                        out = backend.predict(pixels, mask)
                        is_green = np.all(out == green, axis=-1)
                        self.assertEqual(np.argwhere(is_green).tolist(), [[row, col]])
                        self.assertTrue(np.all(out[~is_green] == background))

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
            _make_ort(_grey_inside),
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
                return _grey_inside(output_names, feeds)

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

    def test_directml_preflight_refuses_bad_masked_square_and_accepts_grey_128(self):
        class _Opts:
            def add_free_dimension_override_by_name(self, name, value):
                pass

            def add_session_config_entry(self, key, value):
                pass

        def make_ort(fill_level, profile_path, seen_masks):
            class _Session:
                def get_providers(self):
                    return ['DmlExecutionProvider']

                def disable_fallback(self):
                    pass

                def run(self, _names, feeds):
                    mask = feeds['mask'] > 0.5
                    seen_masks.append(int(mask.sum()))
                    out = np.where(mask, np.float32(fill_level / 255.0), feeds['image']).astype(np.float32)
                    return [out]

                def end_profiling(self):
                    events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': 'DmlExecutionProvider'}}]
                    profile_path.write_text(json.dumps(events), encoding='utf-8')
                    return str(profile_path)

            return SimpleNamespace(
                SessionOptions=_Opts,
                ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
                get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'],
                GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
                InferenceSession=lambda *args, **kwargs: _Session(),
            )

        expected_square_pixels = (WINDOW // 4) ** 2
        for label, level in (('black', 0), ('white', 255), ('40_below', 88), ('40_above', 168)):
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmpdir:
                seen_masks = []
                profile_path = Path(tmpdir) / 'preflight_out.json'
                backend = LamaBackend(b'graph', DML_CANDIDATE, make_ort(level, profile_path, seen_masks), tmpdir)
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()
                self.assertEqual(seen_masks, [expected_square_pixels])
                self.assertFalse(profile_path.exists())

        with tempfile.TemporaryDirectory() as tmpdir:
            seen_masks = []
            profile_path = Path(tmpdir) / 'preflight_ok.json'
            backend = LamaBackend(b'graph', DML_CANDIDATE, make_ort(128, profile_path, seen_masks), tmpdir)
            backend.preflight()
            self.assertIsNotNone(backend.session)
            self.assertEqual(seen_masks, [expected_square_pixels])
            self.assertFalse(profile_path.exists())

    def test_preflight_grey_tolerance_bounds_on_cpu_and_directml(self):
        class _Opts:
            def add_free_dimension_override_by_name(self, name, value):
                pass

            def add_session_config_entry(self, key, value):
                pass

        def make_ort(candidate, level, profile_path):
            provider = 'DmlExecutionProvider' if candidate.backend == 'directml' else 'CPUExecutionProvider'

            class _Session:
                def get_providers(self):
                    return [provider]

                def disable_fallback(self):
                    pass

                def run(self, _names, feeds):
                    out = np.where(feeds['mask'] > 0.5, np.float32(level / 255.0), feeds['image']).astype(np.float32)
                    return [out]

                def end_profiling(self):
                    events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': provider}}]
                    profile_path.write_text(json.dumps(events), encoding='utf-8')
                    return str(profile_path)

            return SimpleNamespace(
                SessionOptions=_Opts,
                ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
                get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'],
                GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
                InferenceSession=lambda *args, **kwargs: _Session(),
            )

        for candidate in (CPU_CANDIDATE, DML_CANDIDATE):
            for level in (127, 129, 113, 143, 112, 144):
                with self.subTest(backend=candidate.backend, accepted=level), tempfile.TemporaryDirectory() as tmpdir:
                    profile_path = Path(tmpdir) / 'preflight.json'
                    backend = LamaBackend(b'graph', candidate, make_ort(candidate, level, profile_path), tmpdir)
                    backend.preflight()
                    self.assertIsNotNone(backend.session)
                    backend.close()
                    self.assertIsNone(backend.session)
                    self.assertFalse(profile_path.exists())

            for level in (111, 145):
                with self.subTest(backend=candidate.backend, refused=level), tempfile.TemporaryDirectory() as tmpdir:
                    profile_path = Path(tmpdir) / 'preflight.json'
                    backend = LamaBackend(b'graph', candidate, make_ort(candidate, level, profile_path), tmpdir)
                    with self.assertRaises(BackendUnavailable):
                        backend.preflight()
                    self.assertFalse(profile_path.exists())

    def test_preflight_drops_graph_bytes_reference_on_cpu_and_directml(self):
        class _Graph:
            pass

        class _Opts:
            def add_free_dimension_override_by_name(self, name, value):
                pass

            def add_session_config_entry(self, key, value):
                pass

        def make_ort(candidate, profile_path):
            provider = 'DmlExecutionProvider' if candidate.backend == 'directml' else 'CPUExecutionProvider'

            class _Session:
                def get_providers(self):
                    return [provider]

                def disable_fallback(self):
                    pass

                def run(self, _names, feeds):
                    out = np.where(feeds['mask'] > 0.5, np.float32(128 / 255.0), feeds['image']).astype(np.float32)
                    return [out]

                def end_profiling(self):
                    events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': provider}}]
                    profile_path.write_text(json.dumps(events), encoding='utf-8')
                    return str(profile_path)

            return SimpleNamespace(
                SessionOptions=_Opts,
                ExecutionMode=SimpleNamespace(ORT_SEQUENTIAL=0),
                get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'],
                GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99),
                InferenceSession=lambda *args, **kwargs: _Session(),
            )

        was_enabled = gc.isenabled()
        gc.disable()
        try:
            for candidate in (CPU_CANDIDATE, DML_CANDIDATE):
                with self.subTest(backend=candidate.backend), tempfile.TemporaryDirectory() as tmpdir:
                    profile_path = Path(tmpdir) / 'preflight.json'
                    graph = _Graph()
                    ref = weakref.ref(graph)
                    backend = LamaBackend(graph, candidate, make_ort(candidate, profile_path), tmpdir)
                    del graph
                    self.assertIsNotNone(ref())
                    backend.preflight()
                    self.assertIsNotNone(backend.session)
                    self.assertIsNone(backend.model)
                    self.assertIsNone(ref())
                    backend.close()
                    self.assertIsNone(backend.session)
        finally:
            if was_enabled:
                gc.enable()

    def test_open_backend_auto_falls_back_to_cpu_when_dxgi_raises_oserror(self):
        fake_ort = _make_ort(_grey_inside)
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
        fake_ort = _make_ort(_grey_inside)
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
                return _grey_inside(output_names, feeds)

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

    def test_run_refuses_outside_mask_mismatch_and_accepts_within_one_step(self):
        h, w = 16, 16
        rows = np.arange(h, dtype=np.float32)[:, None].repeat(w, axis=1)
        cols = np.arange(w, dtype=np.float32)[None, :].repeat(h, axis=0)
        # Distinct values across rows, columns and channels so shifting by one pixel changes every unmasked pixel.
        image = np.stack([
            (40.0 + rows * 10.0) / 255.0,
            (40.0 + cols * 10.0) / 255.0,
            (210.0 - rows * 5.0 - cols * 5.0) / 255.0,
        ], axis=0)[None].astype(np.float32)
        image[0, 0, 0, 0] = np.float32(0.0)
        image[0, 2, h - 1, w - 1] = np.float32(2.0 / 255.0)

        mask = np.zeros((1, 1, h, w), dtype=np.float32)
        mask[:, :, 5:11, 5:11] = 1.0

        def single_pixel_plus(_n, feeds):
            out = feeds['image'].copy()
            out[0, 0, 0, 0] = np.float32(2.0 / 255.0)
            return [out]

        def single_pixel_minus(_n, feeds):
            out = feeds['image'].copy()
            out[0, 2, h - 1, w - 1] = np.float32(0.0)
            return [out]

        refused_cases = (
            ('all_black', lambda _n, feeds: [np.zeros_like(feeds['image'])]),
            ('all_white', lambda _n, feeds: [np.ones_like(feeds['image'])]),
            ('another_picture', lambda _n, feeds: [(1.0 - feeds['image']).astype(np.float32)]),
            ('shifted_x_by_1', lambda _n, feeds: [np.roll(feeds['image'], 1, axis=3)]),
            ('shifted_y_by_1', lambda _n, feeds: [np.roll(feeds['image'], 1, axis=2)]),
            ('single_pixel_plus_2', single_pixel_plus),
            ('single_pixel_minus_2', single_pixel_minus),
        )

        def within_one_step(_n, feeds):
            img = feeds['image']
            masked = feeds['mask'] > 0.5
            sign = np.where((np.arange(h)[:, None] + np.arange(w)[None, :]) % 2 == 0, 1.0, -1.0).astype(np.float32)
            nudged = np.clip(img + sign[None, None] * np.float32(0.999 / 255.0), 0.0, 1.0).astype(np.float32)
            inside = np.where(np.arange(h)[:, None] < h // 2, np.float32(0.0), np.float32(1.0))[None, None]
            return [np.where(masked, inside, nudged).astype(np.float32)]

        for candidate in (DML_CANDIDATE, CPU_CANDIDATE):
            for label, run_fn in refused_cases:
                with self.subTest(backend=candidate.backend, refused=label):
                    ort = _make_ort(run_fn)
                    backend = LamaBackend(b'graph', candidate, ort, 'output')
                    backend.session = ort.InferenceSession()
                    with self.assertRaises(BackendUnavailable):
                        backend.run(image, mask)

            with self.subTest(backend=candidate.backend, accepted='within_1_step_wild_inside'):
                expected = within_one_step(None, {'image': image, 'mask': mask})[0]
                ort = _make_ort(within_one_step)
                backend = LamaBackend(b'graph', candidate, ort, 'output')
                backend.session = ort.InferenceSession()
                out = backend.run(image, mask)
                self.assertEqual(out.dtype, np.float32)
                self.assertTrue(np.array_equal(out, expected))

            with self.subTest(backend=candidate.backend, accepted='all_masked'):
                all_mask = np.ones((1, 1, h, w), dtype=np.float32)
                ort = _make_ort(lambda _n, feeds: [np.zeros_like(feeds['image'])])
                backend = LamaBackend(b'graph', candidate, ort, 'output')
                backend.session = ort.InferenceSession()
                out = backend.run(image, all_mask)
                self.assertTrue(np.array_equal(out, np.zeros_like(image)))

    def test_check_redraws_grey_picture_repeatedly_after_preflight(self):
        for candidate in (DML_CANDIDATE, CPU_CANDIDATE):
            with self.subTest(backend=candidate.backend), tempfile.TemporaryDirectory() as tmpdir:
                profile_path = Path(tmpdir) / 'preflight.json'
                counts = {'sessions': 0, 'profiles': 0}
                mode = {'fill': 128, 'fail': False}
                seen = []

                def fake_run(_names, feeds, state=mode, recorded=seen):
                    recorded.append({
                        'grey': _is_grey_probe(feeds),
                        'masked': int((feeds['mask'] > 0.5).sum()),
                        'unmasked': int((feeds['mask'] <= 0.5).sum()),
                    })
                    if state['fail']:
                        raise RuntimeError('session failed after start')
                    out = np.where(
                        feeds['mask'] > 0.5,
                        np.float32(state['fill'] / 255.0),
                        feeds['image'],
                    ).astype(np.float32)
                    return [out]

                ort = _make_preflight_ort(candidate, fake_run, profile_path, counts)
                backend = LamaBackend(b'graph', candidate, ort, tmpdir)
                backend.preflight()
                self.assertIsNotNone(backend.session)
                self.assertIsNone(backend.model)
                expected_profiles = 1 if candidate.backend == 'directml' else 0
                self.assertEqual(counts, {'sessions': 1, 'profiles': expected_profiles})
                seen.clear()

                for level in (128, 128, 112, 144):
                    mode['fill'] = level
                    backend.check()
                self.assertEqual(len(seen), 4)
                self.assertTrue(all(call['grey'] and call['masked'] > 0 and call['unmasked'] > 0 for call in seen))
                self.assertEqual(counts, {'sessions': 1, 'profiles': expected_profiles})

                for bad_level in (0, 111, 145):
                    mode['fill'] = bad_level
                    before = len(seen)
                    with self.assertRaises(BackendUnavailable):
                        backend.check()
                    self.assertEqual(len(seen), before + 1)
                    self.assertTrue(seen[-1]['grey'])

                mode['fail'] = True
                before = len(seen)
                with self.assertRaises(BackendUnavailable):
                    backend.check()
                self.assertEqual(len(seen), before + 1)

                mode['fail'] = False
                mode['fill'] = 128
                backend.check()
                self.assertEqual(counts, {'sessions': 1, 'profiles': expected_profiles})
                backend.close()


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
        from ocr_device_selection import GpuLost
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

    def test_close_text_groups_mask_neighbour_ink_for_model_and_keep_separate_patches(self):
        bg = np.array([240, 240, 240], dtype=np.uint8)
        ink1 = np.array([255, 0, 0], dtype=np.uint8)
        ink2 = np.array([0, 0, 255], dtype=np.uint8)
        redrawn = np.array([0, 200, 0], dtype=np.uint8)

        arr = np.broadcast_to(bg, (100, 250, 3)).copy()
        arr[42:48, 22:28] = ink1
        arr[42:48, 78:84] = ink2
        image = Image.fromarray(arr)

        probability = np.zeros((100, 250), dtype=np.uint8)
        probability[42:48, 22:28] = 255
        probability[42:48, 78:84] = 255
        regions = [
            {
                'id': 'r1',
                'box': [80.0, 400.0, 40.0, 100.0],
                'textLines': [{'id': 'l1', 'polygon': [[80.0, 400.0], [120.0, 400.0], [120.0, 500.0], [80.0, 500.0]]}],
            },
            {
                'id': 'r2',
                'box': [304.0, 400.0, 40.0, 100.0],
                'textLines': [{'id': 'l2', 'polygon': [[304.0, 400.0], [344.0, 400.0], [344.0, 500.0], [304.0, 500.0]]}],
            },
        ]

        recorded = []

        def record_predict(pixels, selected):
            recorded.append((pixels.copy(), selected.copy()))
            out = pixels.copy()
            out[selected > 0] = redrawn
            return out

        class _R(Restorer):
            def _open(self, device):
                return _StubBackend(CPU_CANDIDATE, record_predict), _info(device, CPU_CANDIDATE)

        res = _R('cpu').restore(image, probability, regions)

        self.assertEqual(len(recorded), 2)
        for idx, (pixels, selected) in enumerate(recorded):
            with self.subTest(crop=idx):
                seen_ink1 = np.all(pixels == ink1, axis=-1)
                seen_ink2 = np.all(pixels == ink2, axis=-1)
                self.assertEqual(int(seen_ink1.sum()), 36)
                self.assertEqual(int(seen_ink2.sum()), 36)
                self.assertTrue(np.all(selected[seen_ink1] > 0))
                self.assertTrue(np.all(selected[seen_ink2] > 0))
                self.assertTrue(np.all(pixels[selected == 0] == bg))

        self.assertEqual(len(res['patches']), 2)
        expected_boxes = ([80.0, 400.0, 40.0, 100.0], [304.0, 400.0, 40.0, 100.0])
        for patch, expected_box in zip(res['patches'], expected_boxes):
            for got, want in zip(patch['box'], expected_box):
                self.assertAlmostEqual(got, want, places=6)
            _, b64 = patch['image'].split(',', 1)
            rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
            self.assertEqual(rgba.shape, (10, 10, 4))
            opaque = rgba[:, :, 3] > 0
            self.assertTrue(np.all(opaque[2:8, 2:8]))
            self.assertTrue(np.all(rgba[opaque, :3] == redrawn))
            self.assertTrue(np.all(rgba[~opaque, :3] == 0))

    def test_restore_long_caption_caps_backend_side_at_768_keeps_aspect_and_exact_mask_patches(self):
        redrawn = np.array([0, 200, 0], dtype=np.uint8)
        cases = (
            ('tall', 300, 1400, (90, 90, 210, 1310)),
            ('wide', 1400, 300, (90, 90, 1310, 210)),
        )
        for orientation, width, height, (gx0, gy0, gx1, gy1) in cases:
            with self.subTest(orientation=orientation):
                image = Image.new('RGB', (width, height), (220, 220, 220))
                probability = np.zeros((height, width), dtype=np.uint8)
                if height > width:
                    probability[gy0:gy1, 140:160] = 255
                    probability[gy0:gy0 + 20, gx0:gx1] = 255
                    probability[gy1 - 20:gy1, gx0:gx1] = 255
                else:
                    probability[140:160, gx0:gx1] = 255
                    probability[gy0:gy1, gx0:gx0 + 20] = 255
                    probability[gy0:gy1, gx1 - 20:gx1] = 255

                nx0, ny0 = gx0 / width * 1000, gy0 / height * 1000
                nx1, ny1 = gx1 / width * 1000, gy1 / height * 1000
                regions = [{
                    'id': 'r1',
                    'box': [nx0, ny0, nx1 - nx0, ny1 - ny0],
                    'textLines': [{'id': 'l1', 'polygon': [[nx0, ny0], [nx1, ny0], [nx1, ny1], [nx0, ny1]]}],
                }]
                expected_mask = restorer.removal_mask(image.size, probability, regions) > 0
                seen_inputs = []

                def fake_predict(pixels, selected):
                    seen_inputs.append((pixels.shape, selected.shape))
                    out = pixels.copy()
                    out[selected > 0] = redrawn
                    return out

                class _R(Restorer):
                    def _open(self, device):
                        return _StubBackend(CPU_CANDIDATE, fake_predict), _info(device, CPU_CANDIDATE)

                res = _R('cpu').restore(image, probability, regions)
                self.assertEqual(res['execution']['device'], 'cpu')
                self.assertEqual(len(seen_inputs), 1)
                (ph, pw, pc), (mh, mw) = seen_inputs[0]
                self.assertEqual((ph, pw, pc), (mh, mw, 3))
                self.assertEqual(max(ph, pw), 768)
                if height > width:
                    self.assertEqual(ph, 768)
                    self.assertLessEqual(abs(pw - ph * width / height), 1.0)
                else:
                    self.assertEqual(pw, 768)
                    self.assertLessEqual(abs(ph - pw * height / width), 1.0)

                covered = np.zeros((height, width), dtype=bool)
                self.assertEqual(len(res['patches']), 1)
                for patch in res['patches']:
                    _, b64 = patch['image'].split(',', 1)
                    rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
                    bx_n, by_n, bw_n, bh_n = patch['box']
                    px0, py0 = round(bx_n * width / 1000), round(by_n * height / 1000)
                    pw_p, ph_p = round(bw_n * width / 1000), round(bh_n * height / 1000)
                    self.assertEqual(rgba.shape, (ph_p, pw_p, 4))
                    opaque = rgba[:, :, 3] > 0
                    self.assertTrue(opaque.any())
                    self.assertTrue((~opaque).any())
                    self.assertTrue((rgba[~opaque, :3] == 0).all())
                    self.assertTrue((rgba[opaque, 3] == 255).all())
                    covered[py0:py0 + ph_p, px0:px0 + pw_p] |= opaque

                self.assertTrue(np.array_equal(covered, expected_mask))
                self.assertEqual(res['maskedPixels'], int(expected_mask.sum()))

    def _restore_one_pixel_line(self, orientation, position):
        redrawn = np.array([0, 255, 0], dtype=np.uint8)
        if orientation == 'vertical':
            width, height = 100, 1536
            probability = np.zeros((height, width), dtype=np.uint8)
            probability[:, position] = 255
            keep = [
                {'id': 'k1', 'box': [0.0, 0.0, position * 10.0, 1000.0]},
                {'id': 'k2', 'box': [(position + 1) * 10.0, 0.0, (width - position - 1) * 10.0, 1000.0]},
            ]
        else:
            width, height = 1536, 100
            probability = np.zeros((height, width), dtype=np.uint8)
            probability[position, :] = 255
            keep = [
                {'id': 'k1', 'box': [0.0, 0.0, 1000.0, position * 10.0]},
                {'id': 'k2', 'box': [0.0, (position + 1) * 10.0, 1000.0, (height - position - 1) * 10.0]},
            ]
        image = Image.new('RGB', (width, height), (200, 200, 200))
        regions = [{
            'id': 'r1',
            'box': [0.0, 0.0, 1000.0, 1000.0],
            'textLines': [{'id': 'l1', 'polygon': [[0.0, 0.0], [1000.0, 0.0], [1000.0, 1000.0], [0.0, 1000.0]]}],
        }]
        seen_masks = []

        def fake_predict(pixels, selected):
            seen_masks.append(selected.copy())
            out = pixels.copy()
            out[selected > 0] = redrawn
            return out

        class _R(Restorer):
            def _open(self, device):
                return _StubBackend(CPU_CANDIDATE, fake_predict), _info(device, CPU_CANDIDATE)

        res = _R('cpu').restore(image, probability, regions, keep=keep)
        self.assertEqual(len(seen_masks), 1)
        return res, seen_masks[0]

    def test_downscaled_1536_group_keeps_one_pixel_line_at_even_positions(self):
        for orientation, expected_shape, axis, expected_patch_shape in (
            ('vertical', (768, 50), 1, (1536, 1, 4)),
            ('horizontal', (50, 768), 0, (1, 1536, 4)),
        ):
            with self.subTest(orientation=orientation):
                res, selected = self._restore_one_pixel_line(orientation, 50)
                self.assertEqual(selected.shape, expected_shape)
                self.assertTrue(selected.any(axis=axis).all())
                self.assertEqual(len(res['patches']), 1)
                _, b64 = res['patches'][0]['image'].split(',', 1)
                rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
                self.assertEqual(rgba.shape, expected_patch_shape)
                self.assertTrue((rgba[:, :, 3] == 255).all())
                self.assertTrue((rgba[:, :, 1] > rgba[:, :, 0]).all())

    def test_auto_gpu_painting_masked_group_and_grey_probe_black_loses_page_to_cpu(self):
        image, probability, regions = _two_tone_two_group_page()
        cpu_color = np.array([40, 210, 60], dtype=np.uint8)
        gpu_broken = [False]
        gpu_seen = []
        opened = []
        backends = {}

        def gpu_run(_names, feeds):
            img = feeds['image'][0]
            mask = feeds['mask'][0, 0] > 0.5
            bg = img[:, ~mask].mean(axis=1)
            kind = 'grey' if _is_grey_probe(feeds) else ('warm' if bg[0] > 0.7 else 'cool')
            gpu_seen.append(kind)
            out = feeds['image'].copy()
            fill = (0.0, 0.0, 0.0) if (gpu_broken[0] and kind != 'warm') else tuple(float(v) for v in bg)
            for ch, value in enumerate(fill):
                out[0, ch, mask] = value
            return [out]

        def cpu_run(_names, feeds):
            mask = feeds['mask'][0, 0] > 0.5
            out = feeds['image'].copy()
            fill = (128.0 / 255.0,) * 3 if _is_grey_probe(feeds) else tuple(float(v) / 255.0 for v in cpu_color)
            for ch, value in enumerate(fill):
                out[0, ch, mask] = value
            return [out]

        with tempfile.TemporaryDirectory() as tmpdir:
            gpu_dir = Path(tmpdir) / 'gpu'
            cpu_dir = Path(tmpdir) / 'cpu'
            gpu_ort = _make_preflight_ort(DML_CANDIDATE, gpu_run, gpu_dir / 'preflight.json')
            cpu_ort = _make_preflight_ort(CPU_CANDIDATE, cpu_run, cpu_dir / 'preflight.json')

            class _R(Restorer):
                def _open(self, device):
                    opened.append(device)
                    if device == 'auto':
                        backend = LamaBackend(b'graph', DML_CANDIDATE, gpu_ort, gpu_dir)
                        backend.preflight()
                        backends['gpu'] = backend
                        return backend, _info(device, DML_CANDIDATE)
                    backend = LamaBackend(b'graph', CPU_CANDIDATE, cpu_ort, cpu_dir)
                    backend.preflight()
                    backends['cpu'] = backend
                    return backend, _info(device, CPU_CANDIDATE)

            r = _R('auto')
            gpu_broken[0] = True
            gpu_seen.clear()
            res = r.restore(image, probability, regions)

            self.assertEqual(gpu_seen, ['warm', 'cool', 'grey'])
            self.assertEqual(opened, ['auto', 'cpu'])
            self.assertIsNone(backends['gpu'].session)
            self.assertIsNotNone(backends['cpu'].session)
            self.assertEqual(res['execution']['device'], 'cpu')
            self.assertEqual(res['execution']['backend'], 'onnxruntime')
            self.assertTrue(res['execution']['gpuLost'])
            self.assertEqual(r.health()['execution']['device'], 'cpu')
            self.assertTrue(r.health()['execution']['gpuLost'])
            self.assertTrue(r.health()['fallbackReason'])
            self.assertEqual(len(res['patches']), 2)
            for patch in res['patches']:
                rgba = _decode_patch(patch)
                opaque = rgba[:, :, 3] > 0
                self.assertTrue(opaque.any())
                self.assertTrue((rgba[opaque, :3] == cpu_color).all())
                self.assertTrue((rgba[~opaque, :3] == 0).all())
            r.engine.close()

    def test_auto_black_background_stays_on_gpu_and_checks_grey_at_most_once(self):
        def make_page(bg, ink, xs):
            width, height = 600, 120
            arr = np.broadcast_to(np.array(bg, dtype=np.uint8), (height, width, 3)).copy()
            probability = np.zeros((height, width), dtype=np.uint8)
            regions = []
            for idx, x0 in enumerate(xs):
                x1 = x0 + 20
                arr[20:40, x0:x1] = ink
                probability[20:40, x0:x1] = 255
                nx0, nx1 = x0 / width * 1000.0, x1 / width * 1000.0
                ny0, ny1 = 20.0 / height * 1000.0, 40.0 / height * 1000.0
                regions.append({
                    'id': f'r{idx}',
                    'box': [nx0, ny0, nx1 - nx0, ny1 - ny0],
                    'textLines': [{'id': f'l{idx}', 'polygon': [[nx0, ny0], [nx1, ny0], [nx1, ny1], [nx0, ny1]]}],
                })
            return Image.fromarray(arr), probability, regions

        gpu_seen = []
        opened = []
        backends = {}

        def healthy_gpu_run(_names, feeds):
            img = feeds['image'][0]
            mask = feeds['mask'][0, 0] > 0.5
            bg = img[:, ~mask].mean(axis=1, dtype=np.float64)
            gpu_seen.append('grey' if _is_grey_probe(feeds) else 'page')
            out = feeds['image'].copy()
            for ch, value in enumerate(bg):
                out[0, ch, mask] = float(value)
            return [out]

        with tempfile.TemporaryDirectory() as tmpdir:
            gpu_dir = Path(tmpdir) / 'gpu'
            gpu_ort = _make_preflight_ort(DML_CANDIDATE, healthy_gpu_run, gpu_dir / 'preflight.json')

            class _R(Restorer):
                def _open(self, device):
                    opened.append(device)
                    if device != 'auto':
                        raise AssertionError('CPU must not be opened')
                    backend = LamaBackend(b'graph', DML_CANDIDATE, gpu_ort, gpu_dir)
                    backend.preflight()
                    backends['gpu'] = backend
                    return backend, _info(device, DML_CANDIDATE)

            r = _R('auto')
            gpu_seen.clear()

            black_img, black_prob, black_regions = make_page((0, 0, 0), (255, 255, 255), (20, 280, 540))
            res_black = r.restore(black_img, black_prob, black_regions)
            self.assertEqual(res_black['execution']['device'], 'gpu')
            self.assertEqual(res_black['execution']['backend'], 'directml')
            self.assertFalse(res_black['execution']['gpuLost'])
            self.assertEqual(r.health()['execution']['device'], 'gpu')
            self.assertFalse(r.health()['execution']['gpuLost'])
            self.assertIsNone(r.health()['fallbackReason'])
            self.assertEqual(opened, ['auto'])
            self.assertIsNotNone(backends['gpu'].session)
            self.assertEqual(len(res_black['patches']), 3)
            for patch in res_black['patches']:
                rgba = _decode_patch(patch)
                opaque = rgba[:, :, 3] > 0
                self.assertTrue(opaque.any())
                self.assertTrue((rgba[opaque, :3] == 0).all())
            self.assertEqual(gpu_seen.count('page'), 3)
            self.assertLessEqual(gpu_seen.count('grey'), 1)

            gpu_seen.clear()
            light_img, light_prob, light_regions = make_page((220, 220, 220), (20, 20, 20), (20, 280))
            res_light = r.restore(light_img, light_prob, light_regions)
            self.assertEqual(res_light['execution']['device'], 'gpu')
            self.assertFalse(res_light['execution']['gpuLost'])
            self.assertEqual(opened, ['auto'])
            self.assertIsNotNone(backends['gpu'].session)
            self.assertEqual(len(res_light['patches']), 2)
            for patch in res_light['patches']:
                rgba = _decode_patch(patch)
                opaque = rgba[:, :, 3] > 0
                self.assertTrue(opaque.any())
                self.assertTrue((rgba[opaque, :3] == 220).all())
            self.assertEqual(gpu_seen.count('page'), 2)
            self.assertEqual(gpu_seen.count('grey'), 0)
            r.engine.close()

    def test_manual_gpu_raises_gpu_failed_on_corrupt_or_black_output_without_opening_cpu(self):
        from ocr_device_selection import GpuLost

        image, probability, regions = _two_tone_two_group_page()
        for mode_name in ('outside_all_black', 'outside_single_pixel_off', 'masked_black_and_grey_black'):
            with self.subTest(failure=mode_name), tempfile.TemporaryDirectory() as tmpdir:
                broken = [False]
                opened = []
                gpu_dir = Path(tmpdir) / 'gpu'

                def gpu_run(_names, feeds, kind=mode_name, flag=broken):
                    img = feeds['image'][0]
                    mask = feeds['mask'][0, 0] > 0.5
                    bg = img[:, ~mask].mean(axis=1)
                    out = feeds['image'].copy()
                    if not flag[0]:
                        for ch, value in enumerate(bg):
                            out[0, ch, mask] = float(value)
                        return [out]
                    if kind == 'outside_all_black':
                        return [np.zeros_like(feeds['image'])]
                    if kind == 'outside_single_pixel_off':
                        for ch, value in enumerate(bg):
                            out[0, ch, mask] = float(value)
                        r_idx, c_idx = np.argwhere(~mask)[0]
                        val = float(out[0, 0, r_idx, c_idx])
                        step = np.float32(2.01 / 255.0)
                        out[0, 0, r_idx, c_idx] = np.float32(val - step) if val > 0.5 else np.float32(val + step)
                        return [out]
                    page_kind = 'grey' if _is_grey_probe(feeds) else ('warm' if bg[0] > 0.7 else 'cool')
                    fill = (0.0, 0.0, 0.0) if page_kind != 'warm' else tuple(float(v) for v in bg)
                    for ch, value in enumerate(fill):
                        out[0, ch, mask] = value
                    return [out]

                gpu_ort = _make_preflight_ort(DML_CANDIDATE, gpu_run, gpu_dir / 'preflight.json')

                class _R(Restorer):
                    def _open(self, device, ort=gpu_ort, out_dir=gpu_dir, log_open=opened):
                        log_open.append(device)
                        if device != 'gpu':
                            raise AssertionError('CPU must not be opened')
                        backend = LamaBackend(b'graph', DML_CANDIDATE, ort, out_dir)
                        backend.preflight()
                        return backend, _info(device, DML_CANDIDATE)

                r = _R('gpu')
                broken[0] = True
                with self.assertRaises(GpuLost) as ctx:
                    r.restore(image, probability, regions)
                self.assertEqual(ctx.exception.args, ('gpu-failed',))
                self.assertEqual(str(ctx.exception), 'gpu-failed')
                self.assertEqual(opened, ['gpu'])
                r.engine.close()

    def test_manual_gpu_black_output_fails_then_keep_only_page_succeeds_without_gpu(self):
        from ocr_device_selection import GpuLost

        image, probability, regions = _two_tone_two_group_page()
        kept_image, kept_probability, kept_regions = _two_group_page()
        kept_probability[:, 80:] = 0
        kept_regions = kept_regions[:1]
        self.assertGreater(int((restorer.removal_mask(kept_image.size, kept_probability, kept_regions) > 0).sum()), 0)
        self.assertEqual(
            int((restorer.removal_mask(kept_image.size, kept_probability, kept_regions, kept_regions) > 0).sum()),
            0,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            gpu_dir = Path(tmpdir) / 'gpu'
            broken = [False]
            gpu_seen = []
            opened = []
            backends = []

            def gpu_run(_names, feeds):
                img = feeds['image'][0]
                mask = feeds['mask'][0, 0] > 0.5
                gpu_seen.append('grey' if _is_grey_probe(feeds) else 'page')
                if broken[0]:
                    return [np.where(feeds['mask'] > 0.5, np.float32(0.0), feeds['image']).astype(np.float32)]
                out = feeds['image'].copy()
                bg = img[:, ~mask].mean(axis=1)
                for ch, value in enumerate(bg):
                    out[0, ch, mask] = float(value)
                return [out]

            gpu_ort = _make_preflight_ort(DML_CANDIDATE, gpu_run, gpu_dir / 'preflight.json')

            class _R(Restorer):
                def _open(self, device):
                    opened.append(device)
                    if device != 'gpu':
                        raise AssertionError('CPU must not be opened')
                    backend = LamaBackend(b'graph', DML_CANDIDATE, gpu_ort, gpu_dir)
                    backend.preflight()
                    backends.append(backend)
                    return backend, _info(device, DML_CANDIDATE)

            r = _R('gpu')
            try:
                self.assertEqual(opened, ['gpu'])
                self.assertEqual(gpu_seen, ['grey'])
                broken[0] = True
                gpu_seen.clear()

                with self.assertRaises(GpuLost) as ctx:
                    r.restore(image, probability, regions)
                self.assertEqual(ctx.exception.args, ('gpu-failed',))
                self.assertEqual(str(ctx.exception), 'gpu-failed')
                self.assertIn('page', gpu_seen)
                self.assertIn('grey', gpu_seen)
                self.assertEqual(opened, ['gpu'])
                self.assertIsNotNone(backends[0].session)

                gpu_seen.clear()
                res = r.restore(kept_image, kept_probability, kept_regions, keep=kept_regions)
                self.assertEqual(res['patches'], [])
                self.assertEqual(gpu_seen, [])
                self.assertEqual(opened, ['gpu'])
                self.assertEqual(res['execution']['device'], 'gpu')
                self.assertEqual(res['execution']['backend'], 'directml')
                self.assertFalse(res['execution']['gpuLost'])
                self.assertEqual(r.health()['execution']['device'], 'gpu')
                self.assertFalse(r.health()['execution']['gpuLost'])
            finally:
                r.engine.close()

    def test_downscaled_group_keeps_every_one_pixel_line_and_unscaled_keeps_exact_mask(self):
        for orientation, expected_shape, axis, expected_patch_shape in (
            ('vertical', (768, 50), 1, (1536, 1, 4)),
            ('horizontal', (50, 768), 0, (1, 1536, 4)),
        ):
            with self.subTest(odd_1536=orientation):
                res, selected = self._restore_one_pixel_line(orientation, 51)
                self.assertEqual(selected.shape, expected_shape)
                self.assertTrue(selected.any(axis=axis).all())
                rgba = _decode_patch(res['patches'][0])
                self.assertEqual(rgba.shape, expected_patch_shape)
                self.assertTrue((rgba[:, :, 3] == 255).all())
                self.assertTrue((rgba[:, :, 1] > rgba[:, :, 0]).all())

        def keep_box(x0, y0, x1, y1, width, height):
            return {
                'id': 'k',
                'box': [
                    (x0 + 0.25) * 1000.0 / width,
                    (y0 + 0.25) * 1000.0 / height,
                    (x1 - x0 - 0.5) * 1000.0 / width,
                    (y1 - y0 - 0.5) * 1000.0 / height,
                ],
            }

        redrawn = np.array([0, 255, 0], dtype=np.uint8)
        strip = 20
        stride = 16
        regions = [{
            'id': 'r1',
            'box': [0.0, 0.0, 1000.0, 1000.0],
            'textLines': [{'id': 'l1', 'polygon': [[0.0, 0.0], [1000.0, 0.0], [1000.0, 1000.0], [0.0, 1000.0]]}],
        }]

        for long_side in (1536, 1000, 2500, 777):
            expected_short = max(8, round(strip * 768 / long_side))
            for orientation in ('columns', 'rows'):
                width, height = (long_side, strip) if orientation == 'columns' else (strip, long_side)
                image = Image.new('RGB', (width, height), (200, 200, 200))
                probability = np.full((height, width), 255, dtype=np.uint8)
                seen_masks = []

                def fake_predict(pixels, selected, recorded=seen_masks):
                    recorded.append(selected.copy())
                    out = pixels.copy()
                    out[selected > 0] = redrawn
                    return out

                class _R(Restorer):
                    def _open(self, device, fn=fake_predict):
                        return _StubBackend(CPU_CANDIDATE, fn), _info(device, CPU_CANDIDATE)

                r = _R('cpu')
                for offset in range(stride):
                    positions = list(range(offset, long_side, stride))
                    gaps = []
                    if offset > 0:
                        gaps.append((0, offset))
                    for pos in positions:
                        if pos + 1 < long_side:
                            gaps.append((pos + 1, min(long_side, pos + stride)))
                    if orientation == 'columns':
                        keep = [keep_box(a, 1, b, strip, width, height) for a, b in gaps]
                    else:
                        keep = [keep_box(1, a, strip, b, width, height) for a, b in gaps]

                    seen_masks.clear()
                    res = r.restore(image, probability, regions, keep=keep)
                    self.assertEqual(len(seen_masks), 1)
                    selected = seen_masks[0]
                    expected_shape = (expected_short, 768) if orientation == 'columns' else (768, expected_short)
                    self.assertEqual(selected.shape, expected_shape)
                    line = selected[-1, :] if orientation == 'columns' else selected[:, -1]
                    for pos in positions:
                        lo = (pos * 768) // long_side
                        hi = ((pos + 1) * 768 + long_side - 1) // long_side
                        self.assertTrue(
                            bool(line[lo:hi].any()),
                            f'ratio 768/{long_side} {orientation} dropped position {pos}',
                        )
                        if pos + stride < long_side:
                            mid = ((pos + stride // 2) * 768) // long_side
                            self.assertEqual(int(line[mid]), 0)
                    rgba = _decode_patch(res['patches'][0])
                    patch_line = rgba[-1, :, :] if orientation == 'columns' else rgba[:, -1, :]
                    self.assertTrue((patch_line[positions, 3] == 255).all())
                    self.assertTrue((patch_line[positions, 1] > patch_line[positions, 0]).all())

        for width, height in ((120, 100), (768, 80)):
            with self.subTest(unscaled=(width, height)):
                image = Image.new('RGB', (width, height), (200, 200, 200))
                probability = np.full((height, width), 255, dtype=np.uint8)
                keep = [
                    keep_box(0, 1, 10, height, width, height),
                    keep_box(11, 1, 16, height, width, height),
                    keep_box(17, 1, 20, height, width, height),
                    keep_box(22, 10, 30, 20, width, height),
                    keep_box(40, 1, width, height, width, height),
                ]
                expected_mask = restorer.removal_mask(image.size, probability, regions, keep) > 0
                self.assertTrue(expected_mask[height // 2, 10])
                self.assertFalse(expected_mask[height // 2, 9])
                self.assertFalse(expected_mask[height // 2, 11])
                self.assertFalse(expected_mask[15, 25])

                seen_masks = []

                def record_unscaled(pixels, selected, recorded=seen_masks):
                    recorded.append(selected.copy())
                    return pixels

                class _RUnscaled(Restorer):
                    def _open(self, device, fn=record_unscaled):
                        return _StubBackend(CPU_CANDIDATE, fn), _info(device, CPU_CANDIDATE)

                _RUnscaled('cpu').restore(image, probability, regions, keep=keep)
                self.assertEqual(len(seen_masks), 1)
                self.assertEqual(seen_masks[0].shape, expected_mask.shape)
                self.assertTrue(np.array_equal(seen_masks[0] > 0, expected_mask))

    def test_broken_gpu_painting_any_group_black_falls_back_on_auto_and_fails_on_manual_gpu(self):
        from ocr_device_selection import GpuLost

        backgrounds = {
            'red': (230, 80, 80),
            'green': (80, 230, 80),
            'blue': (80, 80, 230),
        }
        ink = (25, 25, 25)
        cpu_color = np.array([200, 50, 220], dtype=np.uint8)

        def make_region(idx, x0, y0, size, width, height):
            nx0, nx1 = x0 / width * 1000.0, (x0 + size) / width * 1000.0
            ny0, ny1 = y0 / height * 1000.0, (y0 + size) / height * 1000.0
            return {
                'id': f'r{idx}',
                'box': [nx0, ny0, nx1 - nx0, ny1 - ny0],
                'textLines': [{'id': f'l{idx}', 'polygon': [[nx0, ny0], [nx1, ny0], [nx1, ny1], [nx0, ny1]]}],
            }

        def make_three_group_page():
            width, height, size = 1000, 200, 20
            arr = np.empty((height, width, 3), dtype=np.uint8)
            arr[:, :330] = backgrounds['red']
            arr[:, 330:670] = backgrounds['green']
            arr[:, 670:] = backgrounds['blue']
            probability = np.zeros((height, width), dtype=np.uint8)
            regions = []
            for idx, (x0, y0) in enumerate(((150, 60), (490, 80), (830, 100))):
                arr[y0:y0 + size, x0:x0 + size] = ink
                probability[y0:y0 + size, x0:x0 + size] = 255
                regions.append(make_region(idx, x0, y0, size, width, height))
            return Image.fromarray(arr), probability, regions

        def make_single_group_page():
            width, height, size = 200, 200, 20
            arr = np.broadcast_to(np.array(backgrounds['red'], dtype=np.uint8), (height, width, 3)).copy()
            probability = np.zeros((height, width), dtype=np.uint8)
            x0, y0 = 90, 90
            arr[y0:y0 + size, x0:x0 + size] = ink
            probability[y0:y0 + size, x0:x0 + size] = 255
            return Image.fromarray(arr), probability, [make_region(0, x0, y0, size, width, height)]

        three_page = make_three_group_page()
        single_page = make_single_group_page()
        cases = (
            ('three_first', three_page, ('red', 'green', 'blue'), 'red', 0),
            ('three_middle', three_page, ('red', 'green', 'blue'), 'green', 1),
            ('three_last', three_page, ('red', 'green', 'blue'), 'blue', 2),
            ('single', single_page, ('red',), 'red', 0),
        )

        for label, (image, probability, regions), expected_order, broken_bg, broken_idx in cases:
            for device_pref in ('auto', 'gpu'):
                with self.subTest(case=label, device=device_pref), tempfile.TemporaryDirectory() as tmpdir:
                    broken = [False]
                    gpu_seen = []
                    opened = []
                    backends = {}
                    gpu_dir = Path(tmpdir) / 'gpu'
                    cpu_dir = Path(tmpdir) / 'cpu'

                    def gpu_run(
                        _names,
                        feeds,
                        flag=broken,
                        seen=gpu_seen,
                        bad_bg=broken_bg,
                    ):
                        img = feeds['image'][0]
                        mask = feeds['mask'][0, 0] > 0.5
                        bg = img[:, ~mask].mean(axis=1, dtype=np.float64)
                        if _is_grey_probe(feeds):
                            kind = 'grey'
                        else:
                            bg_255 = bg * 255.0
                            kind = min(
                                backgrounds,
                                key=lambda name: float(
                                    np.abs(bg_255 - np.array(backgrounds[name], dtype=np.float64)).max()
                                ),
                            )
                            err = float(np.abs(bg_255 - np.array(backgrounds[kind], dtype=np.float64)).max())
                            if err > 2.0:
                                kind = 'unexpected'
                        seen.append(kind)
                        out = feeds['image'].copy()
                        fill = (
                            (0.0, 0.0, 0.0)
                            if (flag[0] and kind in (bad_bg, 'grey'))
                            else tuple(float(v) for v in bg)
                        )
                        for ch, value in enumerate(fill):
                            out[0, ch, mask] = value
                        return [out]

                    def cpu_run(_names, feeds):
                        mask = feeds['mask'][0, 0] > 0.5
                        out = feeds['image'].copy()
                        fill = (
                            (128.0 / 255.0,) * 3
                            if _is_grey_probe(feeds)
                            else tuple(float(v) / 255.0 for v in cpu_color)
                        )
                        for ch, value in enumerate(fill):
                            out[0, ch, mask] = value
                        return [out]

                    gpu_ort = _make_preflight_ort(DML_CANDIDATE, gpu_run, gpu_dir / 'preflight.json')
                    cpu_ort = _make_preflight_ort(CPU_CANDIDATE, cpu_run, cpu_dir / 'preflight.json')

                    class _R(Restorer):
                        def _open(
                            self,
                            device,
                            pref=device_pref,
                            g_ort=gpu_ort,
                            c_ort=cpu_ort,
                            g_dir=gpu_dir,
                            c_dir=cpu_dir,
                            log_open=opened,
                            held=backends,
                        ):
                            log_open.append(device)
                            if device in ('auto', 'gpu'):
                                backend = LamaBackend(b'graph', DML_CANDIDATE, g_ort, g_dir)
                                backend.preflight()
                                held['gpu'] = backend
                                return backend, _info(device, DML_CANDIDATE)
                            if pref == 'gpu':
                                raise AssertionError('CPU must not be opened')
                            backend = LamaBackend(b'graph', CPU_CANDIDATE, c_ort, c_dir)
                            backend.preflight()
                            held['cpu'] = backend
                            return backend, _info(device, CPU_CANDIDATE)

                    r = _R(device_pref)
                    try:
                        self.assertEqual(opened, [device_pref])
                        self.assertEqual(gpu_seen, ['grey'])
                        broken[0] = True
                        gpu_seen.clear()

                        if device_pref == 'auto':
                            res = r.restore(image, probability, regions)
                            self.assertEqual(gpu_seen[-1:], ['grey'])
                            self.assertEqual(gpu_seen.count('grey'), 1)
                            page_seen = [k for k in gpu_seen if k != 'grey']
                            self.assertIn(
                                page_seen,
                                (list(expected_order), list(expected_order[:broken_idx + 1])),
                            )
                            self.assertEqual(opened, ['auto', 'cpu'])
                            self.assertIsNone(backends['gpu'].session)
                            self.assertIsNotNone(backends['cpu'].session)
                            self.assertEqual(res['execution']['device'], 'cpu')
                            self.assertEqual(res['execution']['backend'], 'onnxruntime')
                            self.assertTrue(res['execution']['gpuLost'])
                            self.assertEqual(r.health()['execution']['device'], 'cpu')
                            self.assertTrue(r.health()['execution']['gpuLost'])
                            self.assertTrue(r.health()['fallbackReason'])
                            self.assertEqual(len(res['patches']), len(expected_order))
                            if len(expected_order) == 3:
                                xs = [p['box'][0] for p in res['patches']]
                                self.assertLess(xs[0], xs[1])
                                self.assertLess(xs[1], xs[2])
                            for patch in res['patches']:
                                rgba = _decode_patch(patch)
                                opaque = rgba[:, :, 3] > 0
                                self.assertTrue(opaque.any())
                                self.assertTrue((rgba[opaque, :3] == cpu_color).all())
                                self.assertTrue((rgba[~opaque, :3] == 0).all())
                        else:
                            with self.assertRaises(GpuLost) as ctx:
                                r.restore(image, probability, regions)
                            self.assertEqual(ctx.exception.args, ('gpu-failed',))
                            self.assertEqual(str(ctx.exception), 'gpu-failed')
                            self.assertEqual(gpu_seen[-1:], ['grey'])
                            self.assertEqual(gpu_seen.count('grey'), 1)
                            page_seen = [k for k in gpu_seen if k != 'grey']
                            self.assertIn(
                                page_seen,
                                (list(expected_order), list(expected_order[:broken_idx + 1])),
                            )
                            self.assertEqual(opened, ['gpu'])
                            self.assertNotIn('cpu', backends)
                    finally:
                        r.engine.close()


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
        from ocr_device_selection import GpuLost
        secret_text = 's' * 32
        body = self._restore_payload()
        server = service.WorkerServer(('127.0.0.1', 0), ctd_service.CTDHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            port = server.server_address[1]
            with mock.patch.object(service, 'WORKER_SECRET', secret_text.encode('ascii')):
                gpu_lost_restorer = SimpleNamespace(
                    restore=mock.MagicMock(side_effect=GpuLost('gpu-failed'))
                )
                with mock.patch.object(ctd_service.CTDHandler, 'restorer', gpu_lost_restorer):
                    status, data = self._post_restore(port, secret_text, body)
                self.assertEqual(status, 500)
                self.assertEqual(data, {'error': 'gpu-failed'})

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
