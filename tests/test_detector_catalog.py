"""Detector catalog contract: settings, integrity and region limits. No model is loaded."""
import json
from pathlib import Path
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT/'reader'))
from detector_catalog import PPAssets, PPDetector, selection, split_large_regions, validate_settings, MAX_LINES_PER_REGION
from ocr_device_selection import BackendUnavailable, DeviceCandidate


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
    def _pp_detector(self, mode='auto', fail_on_call=1):
        detector = PPDetector.__new__(PPDetector)
        detector.settings = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': mode}
        detector.lock = threading.Lock()
        detector.layout = SimpleNamespace(
            is_degenerate=lambda *a: False,
            adapt=lambda img, data: {'regions': [], 'mask': np.zeros((img.height, img.width), np.uint8)},
        )
        detector.assets = SimpleNamespace(entry={'revision': 'rev-1', 'layoutRevision': 'pp-layout-mask-v3'})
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

        detector.backend = SimpleNamespace(
            candidate=DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0'),
            polygons=gpu_polygons,
            close=lambda: events.append('gpu-closed'),
        )
        detector.info = {'execution': {'backend': 'directml', 'device': 'gpu'}, 'fallbackReason': None}
        detector.execution = {
            'backend': 'directml',
            'device': 'gpu',
            'adapter': {'backend': 'directml'},
            'precision': 'float32',
        }

        def open_cpu(*args):
            events.append('cpu-opened')
            cpu_backend = SimpleNamespace(
                candidate=DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu'),
                polygons=cpu_polygons,
                close=lambda: events.append('cpu-closed'),
            )
            return cpu_backend, {'execution': {'backend': 'pytorch', 'device': 'cpu'}, 'fallbackReason': None}

        detector._open = open_cpu
        return detector, events

    def test_auto_falls_back_to_cpu_and_reuses_it_without_reopening(self):
        detector, events = self._pp_detector('auto', fail_on_call=1)
        image = Image.new('RGB', (16, 16), 'white')
        first = detector.detect(image)
        self.assertEqual(first['execution']['device'], 'cpu')
        self.assertIn('gpu-closed', events)
        self.assertEqual(events.count('cpu-opened'), 1)
        self.assertEqual(events.count('cpu-polygons'), 1)
        second = detector.detect(image)
        self.assertEqual(second['execution']['device'], 'cpu')
        self.assertEqual(events.count('cpu-opened'), 1)
        self.assertEqual(events.count('cpu-polygons'), 2)
        self.assertNotIn('gpu-polygons', events)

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
        second = detector.detect(image)
        self.assertEqual(second['execution']['device'], 'cpu')
        self.assertEqual(first['execution']['device'], 'gpu')


if __name__ == '__main__':
    unittest.main()
