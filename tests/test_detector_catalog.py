"""Detector catalog contract: settings, integrity and region limits. No model is loaded."""
import contextlib
import json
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
sys.path.insert(0, str(ROOT/'reader'))
from detector_catalog import PPAssets, PPBackend, PPDetector, check_boxes, selection, split_large_regions, validate_settings, MAX_LINES_PER_REGION
from ocr_device_selection import BackendUnavailable, DeviceCandidate, DeviceEngine, DeviceState
import ocr_gpu_helpers
import pp_layout


def line(i):
    y = i*2
    return {'id': f'p{i}', 'polygon': [[10, y], [20, y], [20, y+1], [10, y+1]]}


class DetectorCatalogTests(unittest.TestCase):
    def test_default_is_pp_on_auto(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(selection(root), {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'})

    def test_rejects_unknown_values_paths_and_ctd_on_gpu(self):
        for value in [{'schemaVersion': 1, 'model': 'rtdetr', 'device': 'cpu'}, {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'cuda'},
                      {'schemaVersion': 1, 'model': 'ctd', 'device': 'gpu'}, {'schemaVersion': 1, 'model': 'ctd', 'device': 'cpu', 'path': 'x.onnx'}]:
            with self.assertRaises(ValueError):validate_settings(value)

    def test_large_region_is_split_without_dropping_or_reordering_lines(self):
        lines = [line(i) for i in range(MAX_LINES_PER_REGION*2+5)]
        parts = split_large_regions([{'id': 'g1', 'box': [10, 0, 10, 600], 'kind': 'text', 'textLines': lines}])
        self.assertEqual([p['id'] for p in parts], ['g1-1', 'g1-2', 'g1-3'])
        self.assertEqual([l['id'] for p in parts for l in p['textLines']], [l['id'] for l in lines])
        for part in parts:
            x, y, w, h = part['box']
            self.assertLessEqual(len(part['textLines']), MAX_LINES_PER_REGION)
            self.assertTrue(all(x <= px <= x+w and y <= py <= y+h for l in part['textLines'] for px, py in l['polygon']))

    def test_small_region_is_unchanged(self):
        region = {'id': 'g1', 'box': [10, 0, 10, 10], 'textLines': [line(1)]}
        self.assertIs(split_large_regions([region])[0], region)

    def test_tampered_pp_weight_is_rejected(self):
        lock = json.loads((ROOT/'reader/detector-catalog-lock.json').read_text(encoding='utf-8'))
        with tempfile.TemporaryDirectory() as root:
            (Path(root)/'reader').mkdir();(Path(root)/'reader/detector-catalog-lock.json').write_text(json.dumps(lock), encoding='utf-8')
            folder = Path(root)/'.runtime/detector-models/ppocrv6-small';folder.mkdir(parents=True)
            for name, record in lock['models']['ppocrv6-small']['files'].items():(folder/name).write_bytes(b'x'*record['bytes'])
            with self.assertRaises(ValueError):PPAssets(root)

    def test_extra_file_in_pp_folder_is_rejected(self):
        import hashlib
        payloads = {
            'config.json': b'{}',
            'model-gpu.onnx': b'onnx',
        }
        lock = {
            'schemaVersion': 1,
            'models': {
                'ppocrv6-small': {
                    'name': 'PP-OCRv6 small',
                    'revision': 'rev-1',
                    'license': 'Apache-2.0',
                    'layoutRevision': 'pp-layout-mask-v3',
                    'postprocess': {},
                    'gpuGraph': 'model-gpu.onnx',
                    'files': {
                        name: {'sha256': hashlib.sha256(data).hexdigest(), 'bytes': len(data)}
                        for name, data in payloads.items()
                    },
                }
            },
        }
        with tempfile.TemporaryDirectory() as root:
            (Path(root)/'reader').mkdir()
            (Path(root)/'reader/detector-catalog-lock.json').write_text(json.dumps(lock), encoding='utf-8')
            folder = Path(root)/'.runtime/detector-models/ppocrv6-small'
            folder.mkdir(parents=True)
            for name, data in payloads.items():
                (folder/name).write_bytes(data)
            PPAssets(root)
            (folder/'model.safetensors.bak').write_bytes(b'extra')
            with self.assertRaises(ValueError):
                PPAssets(root)


class PPDetectorFallbackTests(unittest.TestCase):
    def _pp_detector(self, mode='auto', fail_on_call=1, fail_cpu=False):
        detector = PPDetector.__new__(PPDetector)
        detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': mode}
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
        gpu_calls = [0]
        empty_polygons = {'boxes': np.zeros((0, 4, 2), np.float32), 'scores': np.zeros((0,), np.float32)}

        def gpu_polygons(image):
            gpu_calls[0] += 1
            if gpu_calls[0] >= fail_on_call:
                raise BackendUnavailable('dml lost')
            events.append('gpu-polygons')
            return empty_polygons

        def cpu_polygons(image):
            events.append('cpu-polygons')
            return empty_polygons

        gpu_backend = SimpleNamespace(
            candidate=DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0'),
            polygons=gpu_polygons,
            check=lambda: events.append('gpu-check'),
            close=lambda: events.append('gpu-closed'),
        )

        def opener(device):
            if device == 'cpu':
                if fail_cpu:
                    raise RuntimeError('cpu open failed')
                events.append('cpu-opened')
                cpu_backend = SimpleNamespace(
                    candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu'),
                    polygons=cpu_polygons,
                    close=lambda: events.append('cpu-closed'),
                )
                return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        detector.engine = DeviceEngine('Detector', mode, opener, cpu_backend='pytorch')
        return detector, events

    def test_pp_detector_holds_engine_and_drops_old_attributes(self):
        detector, _ = self._pp_detector('auto')
        for attr in ('settings', 'lock', 'layout', 'assets', 'engine'):
            self.assertTrue(hasattr(detector, attr), attr)
        for old in ('backend', 'info', 'execution', '_use', '_open_cpu', 'open_ocr', 'fallback_reason'):
            self.assertFalse(hasattr(detector, old), old)

    def test_auto_falls_back_to_cpu_and_reuses_it_without_reopening(self):
        detector, events = self._pp_detector('auto', fail_on_call=1)
        image = Image.new('RGB', (16, 16), 'white')
        first = detector.detect(image)
        self.assertEqual(first['execution']['device'], 'cpu')
        self.assertTrue(first['execution']['gpuLost'])
        self.assertIn('gpu-closed', events)
        self.assertLess(events.index('gpu-closed'), events.index('cpu-opened'))
        self.assertEqual(events.count('cpu-opened'), 1)
        self.assertEqual(events.count('cpu-polygons'), 1)
        second = detector.detect(image)
        self.assertEqual(second['execution']['device'], 'cpu')
        self.assertTrue(second['execution']['gpuLost'])
        self.assertEqual(events.count('cpu-opened'), 1)
        self.assertEqual(events.count('cpu-polygons'), 2)
        self.assertNotIn('gpu-polygons', events)

        health = detector.health()
        self.assertTrue(health['ready'])
        self.assertEqual(health['execution']['device'], 'cpu')
        self.assertEqual(health['execution']['backend'], 'pytorch')
        self.assertTrue(health['execution']['gpuLost'])
        self.assertTrue(health['detector']['fallbackReason'])

    def test_gpu_mode_propagates_backend_unavailable_without_opening_cpu(self):
        detector, events = self._pp_detector('gpu', fail_on_call=1)
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(BackendUnavailable):
            detector.detect(image)
        self.assertNotIn('cpu-opened', events)

    def test_earlier_gpu_result_keeps_gpu_execution_after_fallback(self):
        detector, _ = self._pp_detector('auto', fail_on_call=2)
        image = Image.new('RGB', (16, 16), 'white')
        first = detector.detect(image)
        self.assertEqual(first['execution']['device'], 'gpu')
        self.assertFalse(first['execution']['gpuLost'])
        second = detector.detect(image)
        self.assertEqual(second['execution']['device'], 'cpu')
        self.assertTrue(second['execution']['gpuLost'])
        self.assertEqual(first['execution']['device'], 'gpu')
        self.assertFalse(first['execution']['gpuLost'])

    def test_health_without_backend_is_unready_and_never_mixes_two_states(self):
        detector, _ = self._pp_detector('auto', fail_on_call=1, fail_cpu=True)
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(BackendUnavailable):
            detector.detect(image)
        health = detector.health()
        self.assertFalse(health['ready'])
        self.assertEqual(
            health['execution'],
            {'backend': None, 'device': 'cpu', 'adapter': None, 'precision': 'float32', 'gpuLost': True},
        )
        self.assertTrue(health['detector']['fallbackReason'])

        # health() snapshots engine.state once and uses that same state for execution and fallbackReason
        gpu_state = DeviceState(SimpleNamespace(candidate=DeviceCandidate('directml', 0, 'intel', 'GPU', 'dxgi:0')), {'fallbackReason': None}, False)
        cpu_state = DeviceState(SimpleNamespace(candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')), {'fallbackReason': 'cpu fallback'}, True)
        seen_states = []

        class RacingEngine:
            def __init__(self):
                self._calls = 0

            @property
            def state(self):
                self._calls += 1
                return gpu_state if self._calls == 1 else cpu_state

            def execution(self, state=None):
                seen_states.append(state)
                return {'backend': state.backend.candidate.backend, 'device': 'gpu' if not state.lost else 'cpu', 'adapter': None, 'precision': 'float32', 'gpuLost': state.lost}

            def fallback_reason(self, state=None):
                seen_states.append(state)
                return 'lost' if state.lost else None

        detector.engine = RacingEngine()
        h = detector.health()
        self.assertTrue(h['ready'])
        self.assertEqual(h['execution']['device'], 'gpu')
        self.assertIsNone(h['detector']['fallbackReason'])
        self.assertEqual(seen_states, [gpu_state, gpu_state])

    def _pp_backend_with_fake_session(self, tmpdir, run_fn):
        def fake_processor(*, images, return_tensors):
            arr = np.asarray(images.convert('RGB'), dtype=np.float32) / 255.0
            return {
                'pixel_values': SimpleNamespace(numpy=lambda a=arr: a[None, ...]),
                'target_sizes': [(images.height, images.width)],
            }

        def fake_post_process(outputs, target_sizes=None, **kwargs):
            if float(outputs.last_hidden_state[0, 0, 0]) > 0.5:
                return [{
                    'boxes': np.array([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32),
                    'scores': np.array([0.95], dtype=np.float32),
                }]
            return [{
                'boxes': np.zeros((0, 4, 2), dtype=np.float32),
                'scores': np.zeros((0,), dtype=np.float32),
            }]

        fake_processor.post_process_object_detection = fake_post_process

        backend = PPBackend.__new__(PPBackend)
        backend.candidate = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
        backend.output = Path(tmpdir)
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
        backend._open_session = lambda prefix: SimpleNamespace(run=run_fn)
        return backend

    def test_directml_zero_output_after_good_start_falls_back_to_cpu_with_gpu_lost(self):
        with tempfile.TemporaryDirectory() as tmp:
            preflight_done = [False]

            def fake_run(_names, _inputs):
                if not preflight_done[0]:
                    return [np.ones((1, 1, 4), dtype=np.float32)]
                return [np.zeros((1, 1, 4), dtype=np.float32)]

            gpu_backend = self._pp_backend_with_fake_session(tmp, fake_run)
            with mock.patch.object(
                ocr_gpu_helpers,
                'finish_profile',
                return_value=(Path(tmp) / 'profile.json', {'execution': 'gpu-provider-observed'}),
            ):
                gpu_backend.preflight()
            preflight_done[0] = True

            cpu_backend = SimpleNamespace(
                candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu'),
                polygons=lambda image: {
                    'boxes': np.array([[[10, 10], [50, 10], [50, 50], [10, 50]]], dtype=np.float32),
                    'scores': np.array([0.9], dtype=np.float32),
                },
                close=lambda: None,
            )

            def opener(device):
                if device == 'cpu':
                    return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
                return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

            detector = PPDetector.__new__(PPDetector)
            detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'}
            detector.lock = threading.Lock()
            detector.layout = SimpleNamespace(
                is_degenerate=lambda *a: False,
                adapt=lambda img, data: {
                    'regions': [{'id': 'r1', 'box': [0, 0, 100, 100], 'textLines': data['regions']}] if data['regions'] else [],
                    'mask': np.zeros((img.height, img.width), np.uint8),
                },
            )
            detector.assets = SimpleNamespace(
                entry={'revision': 'rev-1', 'layoutRevision': 'pp-layout-mask-v3', 'name': 'PP-OCRv6 small', 'license': 'Apache-2.0'}
            )
            detector.engine = DeviceEngine('Detector', 'auto', opener, cpu_backend='pytorch')

            result = detector.detect(Image.new('RGB', (256, 256), 'white'))
            self.assertEqual(result['execution']['device'], 'cpu')
            self.assertTrue(result['execution']['gpuLost'])
            self.assertEqual(len(result['regions']), 1)

    def test_blank_page_on_healthy_gpu_stays_on_gpu(self):
        with tempfile.TemporaryDirectory() as tmp:
            def fake_run(_names, inputs):
                if (inputs['pixel_values'] < 0.5).any():
                    return [np.ones((1, 1, 4), dtype=np.float32)]
                return [np.zeros((1, 1, 4), dtype=np.float32)]

            gpu_backend = self._pp_backend_with_fake_session(tmp, fake_run)
            with mock.patch.object(
                ocr_gpu_helpers,
                'finish_profile',
                return_value=(Path(tmp) / 'profile.json', {'execution': 'gpu-provider-observed'}),
            ):
                gpu_backend.preflight()

            cpu_opened = [False]

            def opener(device):
                if device == 'cpu':
                    cpu_opened[0] = True
                return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

            detector = PPDetector.__new__(PPDetector)
            detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'}
            detector.lock = threading.Lock()
            detector.layout = SimpleNamespace(
                is_degenerate=lambda *a: False,
                adapt=lambda img, data: {
                    'regions': [{'id': 'r1', 'box': [0, 0, 100, 100], 'textLines': data['regions']}] if data['regions'] else [],
                    'mask': np.zeros((img.height, img.width), np.uint8),
                },
            )
            detector.assets = SimpleNamespace(
                entry={'revision': 'rev-1', 'layoutRevision': 'pp-layout-mask-v3', 'name': 'PP-OCRv6 small', 'license': 'Apache-2.0'}
            )
            detector.engine = DeviceEngine('Detector', 'auto', opener, cpu_backend='pytorch')

            result = detector.detect(Image.new('RGB', (256, 256), 'white'))
            self.assertEqual(result['execution']['device'], 'gpu')
            self.assertFalse(result['execution']['gpuLost'])
            self.assertEqual(result['regions'], [])
            self.assertFalse(cpu_opened[0])

    def test_concurrent_detect_uses_worker_lock_and_health_answers_while_cpu_opens(self):
        gpu_entered = threading.Event()
        gpu_release = threading.Event()
        cpu_entered = threading.Event()
        cpu_release = threading.Event()
        gpu_closes = [0]
        cpu_opens = [0]
        empty_polygons = {'boxes': np.zeros((0, 4, 2), np.float32), 'scores': np.zeros((0,), np.float32)}

        def gpu_polygons(image):
            gpu_entered.set()
            if not gpu_release.wait(timeout=5.0):
                raise AssertionError('timed out waiting for gpu_release')
            raise BackendUnavailable('dml lost')

        gpu_backend = SimpleNamespace(
            candidate=DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0'),
            polygons=gpu_polygons,
            close=lambda: gpu_closes.__setitem__(0, gpu_closes[0] + 1),
        )
        cpu_backend = SimpleNamespace(
            candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu'),
            polygons=lambda image: empty_polygons,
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

        detector = PPDetector.__new__(PPDetector)
        detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'}
        detector.lock = threading.Lock()
        detector.layout = SimpleNamespace(
            is_degenerate=lambda *a: False,
            adapt=lambda img, data: {'regions': [], 'mask': np.zeros((img.height, img.width), np.uint8)},
        )
        detector.assets = SimpleNamespace(
            entry={'revision': 'rev-1', 'layoutRevision': 'pp-layout-mask-v3', 'name': 'PP-OCRv6 small', 'license': 'Apache-2.0'}
        )
        detector.engine = DeviceEngine('Detector', 'auto', opener, cpu_backend='pytorch')

        image = Image.new('RGB', (16, 16), 'white')
        outcomes = [None, None]
        errors = [None, None]
        t2_started = threading.Event()

        def run_first():
            try:
                outcomes[0] = detector.detect(image)
            except BaseException as exc:
                errors[0] = exc

        def run_second():
            try:
                t2_started.set()
                outcomes[1] = detector.detect(image)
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
        health_during_open = detector.health()
        self.assertFalse(health_during_open['ready'])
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


class PPBackendValidationTests(unittest.TestCase):
    def _pp_backend(self, backend_name, output_array=None, run_error=None):
        import torch

        b = PPBackend.__new__(PPBackend)
        b.candidate = (
            DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
            if backend_name == 'directml'
            else DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
        )
        b.torch = torch
        b.runtime_errors = ()
        b.assets = SimpleNamespace(entry={'postprocess': {}})
        b.processor = mock.MagicMock(return_value={
            'pixel_values': torch.zeros((1, 3, 8, 8), dtype=torch.float32),
            'target_sizes': torch.tensor([[8, 8]]),
        })
        b.processor.post_process_object_detection.return_value = [
            {'boxes': np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], np.float32), 'scores': np.ones((1,), np.float32)}
        ]
        if backend_name == 'cpu':
            b.session = None
            b.model = lambda **batch: SimpleNamespace(last_hidden_state=torch.from_numpy(output_array))
        else:
            b.model = None

            def run(_names, _feeds):
                if run_error is not None:
                    raise run_error
                return [output_array]

            b.session = SimpleNamespace(run=run)
        return b

    def test_directml_rejects_out_of_range_nan_inf_and_runtime_error(self):
        image = Image.new('RGB', (16, 16), 'white')
        for bad in (-0.02, 1.02, float('nan'), float('inf'), float('-inf')):
            with self.subTest(bad=bad):
                arr = np.full((1, 2, 4), 0.5, dtype=np.float32)
                arr[0, 0, 0] = bad
                backend = self._pp_backend('directml', output_array=arr)
                with self.assertRaises(BackendUnavailable):
                    backend.polygons(image)

        backend_err = self._pp_backend('directml', run_error=RuntimeError('dml fail'))
        with self.assertRaises(BackendUnavailable):
            backend_err.polygons(image)

    def test_directml_accepts_values_within_range_and_cpu_skips_range_check(self):
        image = Image.new('RGB', (16, 16), 'white')
        ok = np.array([[[-0.01, 0.0, 1.0, 1.01]]], dtype=np.float32)
        self._pp_backend('directml', output_array=ok).polygons(image)

        cpu_out = np.array([[[float('nan'), -5.0, 99.0, float('inf')]]], dtype=np.float32)
        self._pp_backend('cpu', output_array=cpu_out).polygons(image)


class CheckBoxesTests(unittest.TestCase):
    def _quad(self, x0, y0, x1, y1):
        return [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]

    def test_check_boxes_accepts_box_within_16px_of_reference(self):
        check_boxes(np.asarray([self._quad(94, 29, 162, 219)], dtype=np.float32))
        check_boxes(np.asarray([self._quad(94 - 16, 29 + 16, 162 + 16, 219 - 16)], dtype=np.float32))
        check_boxes(np.asarray([self._quad(0, 0, 10, 10), self._quad(100, 35, 155, 210)], dtype=np.float32))

    def test_check_boxes_rejects_empty_or_outside_16px(self):
        with self.assertRaises(BackendUnavailable):
            check_boxes(np.zeros((0, 4, 2), dtype=np.float32))

        for bad in (
            self._quad(94 - 17, 29, 162, 219),
            self._quad(94, 29 + 17, 162, 219),
            self._quad(94, 29, 162 + 17, 219),
            self._quad(94, 29, 162, 219 - 17),
        ):
            with self.subTest(bad=bad), self.assertRaises(BackendUnavailable):
                check_boxes(np.asarray([bad], dtype=np.float32))


class PPDetectorSilentAndInvalidTests(unittest.TestCase):
    GOOD = [[25.0, 25.0], [55.0, 25.0], [55.0, 205.0], [25.0, 205.0]]
    EDGE_SLIVER = [[80.0, 399.6], [320.0, 399.6], [320.0, 400.2], [80.0, 400.2]]
    CLAMPED_ZERO = [[405.0, 10.0], [410.0, 10.0], [410.0, 50.0], [405.0, 50.0]]
    COLLINEAR = [[100.0, 100.0], [150.0, 150.0], [200.0, 200.0], [120.0, 120.0]]

    def _make(self, mode, gpu_output, *, check_fails=False, cpu_output=None):
        calls = []
        default_cpu = {
            'boxes': np.asarray([self.GOOD], dtype=np.float32),
            'scores': np.asarray([0.9], dtype=np.float32),
        }

        def gpu_polygons(image):
            calls.append('gpu.polygons')
            return gpu_output

        def gpu_check():
            calls.append('gpu.check')
            if check_fails:
                raise BackendUnavailable('directml: missing test box')

        def cpu_polygons(image):
            calls.append('cpu.polygons')
            return default_cpu if cpu_output is None else cpu_output

        def cpu_check():
            calls.append('cpu.check')

        gpu_backend = SimpleNamespace(
            candidate=DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0'),
            polygons=gpu_polygons,
            check=gpu_check,
            close=lambda: calls.append('gpu.close'),
        )
        cpu_backend = SimpleNamespace(
            candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu'),
            polygons=cpu_polygons,
            check=cpu_check,
            close=lambda: calls.append('cpu.close'),
        )

        def opener(device):
            if device == 'cpu':
                return cpu_backend, {'fallbacks': [], 'fallbackReason': None}
            return gpu_backend, {'fallbacks': [], 'fallbackReason': None}

        detector = PPDetector.__new__(PPDetector)
        detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': mode}
        detector.lock = threading.Lock()
        detector.layout = pp_layout
        detector.assets = SimpleNamespace(
            entry={
                'revision': 'rev-1',
                'layoutRevision': 'pp-layout-mask-v3',
                'name': 'PP-OCRv6 small',
                'license': 'Apache-2.0',
            }
        )
        detector.engine = DeviceEngine('Detector', mode, opener, cpu_backend='pytorch')
        return detector, calls

    def test_gpu_no_usable_line_checks_backend_before_accepting_empty_page(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        only_dropped = {
            'boxes': np.asarray([self.EDGE_SLIVER, self.CLAMPED_ZERO, self.COLLINEAR], dtype=np.float32),
            'scores': np.asarray([0.9, 0.9, 0.9], dtype=np.float32),
        }
        image = Image.new('RGB', (400, 400), 'white')
        for label, payload in (('no_boxes', empty), ('only_dropped_boxes', only_dropped)):
            with self.subTest(case=label):
                detector, calls = self._make('auto', payload, check_fails=False)
                result = detector.detect(image)
                self.assertEqual(result['regions'], [])
                self.assertEqual(result['execution']['device'], 'gpu')
                self.assertFalse(result['execution']['gpuLost'])
                self.assertEqual(calls, ['gpu.polygons', 'gpu.check'])

    def test_gpu_no_usable_line_when_check_fails_falls_back_under_auto_and_raises_under_gpu(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        only_dropped = {
            'boxes': np.asarray([self.EDGE_SLIVER, self.CLAMPED_ZERO], dtype=np.float32),
            'scores': np.asarray([0.9, 0.9], dtype=np.float32),
        }
        image = Image.new('RGB', (400, 400), 'white')
        for label, payload in (('no_boxes', empty), ('only_dropped_boxes', only_dropped)):
            with self.subTest(mode='auto', case=label):
                detector, calls = self._make('auto', payload, check_fails=True)
                result = detector.detect(image)
                self.assertEqual(result['execution']['device'], 'cpu')
                self.assertTrue(result['execution']['gpuLost'])
                self.assertEqual(len(result['regions']), 1)
                self.assertEqual(calls, ['gpu.polygons', 'gpu.check', 'gpu.close', 'cpu.polygons'])

            with self.subTest(mode='gpu', case=label):
                detector, calls = self._make('gpu', payload, check_fails=True)
                with self.assertRaises(BackendUnavailable):
                    detector.detect(image)
                self.assertEqual(calls, ['gpu.polygons', 'gpu.check'])

    def test_usable_line_or_cpu_never_calls_check(self):
        image = Image.new('RGB', (400, 400), 'white')
        gpu_usable = {
            'boxes': np.asarray([self.COLLINEAR, self.GOOD], dtype=np.float32),
            'scores': np.asarray([0.9, 0.9], dtype=np.float32),
        }
        detector, calls = self._make('auto', gpu_usable, check_fails=True)
        result = detector.detect(image)
        self.assertEqual(len(result['regions']), 1)
        self.assertEqual(calls, ['gpu.polygons'])

        cpu_empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        cpu_detector, cpu_calls = self._make('cpu', {}, cpu_output=cpu_empty)
        cpu_result = cpu_detector.detect(image)
        self.assertEqual(cpu_result['regions'], [])
        self.assertEqual(cpu_calls, ['cpu.polygons'])

    def test_invalid_numbers_from_gpu_fail_gpu_and_from_cpu_stay_value_error(self):
        image = Image.new('RGB', (400, 400), 'white')
        bad_cases = (
            ('nan_corner', {
                'boxes': np.asarray([[[float('nan'), 25.0], [55.0, 25.0], [55.0, 205.0], [25.0, 205.0]]], dtype=np.float32),
                'scores': np.asarray([0.9], dtype=np.float32),
            }),
            ('inf_corner', {
                'boxes': np.asarray([[[float('inf'), 25.0], [55.0, 25.0], [55.0, 205.0], [25.0, 205.0]]], dtype=np.float32),
                'scores': np.asarray([0.9], dtype=np.float32),
            }),
            ('score_above_one', {
                'boxes': np.asarray([self.GOOD], dtype=np.float32),
                'scores': np.asarray([1.2], dtype=np.float32),
            }),
            ('count_mismatch', {
                'boxes': np.asarray([self.GOOD, self.GOOD], dtype=np.float32),
                'scores': np.asarray([0.9], dtype=np.float32),
            }),
        )
        for label, payload in bad_cases:
            with self.subTest(mode='auto', case=label):
                detector, calls = self._make('auto', payload)
                result = detector.detect(image)
                self.assertEqual(result['execution']['device'], 'cpu')
                self.assertTrue(result['execution']['gpuLost'])
                self.assertEqual(calls, ['gpu.polygons', 'gpu.close', 'cpu.polygons'])

            with self.subTest(mode='gpu', case=label):
                detector, calls = self._make('gpu', payload)
                with self.assertRaises(BackendUnavailable):
                    detector.detect(image)
                self.assertEqual(calls, ['gpu.polygons'])

            with self.subTest(mode='cpu', case=label):
                detector, calls = self._make('cpu', {}, cpu_output=payload)
                with self.assertRaises(ValueError) as ctx:
                    detector.detect(image)
                self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                self.assertEqual(calls, ['cpu.polygons'])


if __name__ == '__main__':
    unittest.main()
