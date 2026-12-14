"""Detector catalog contract: settings, integrity and region limits. No model is loaded."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT/'reader'))
from detector_catalog import PPAssets, selection, split_large_regions, validate_settings, MAX_LINES_PER_REGION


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


if __name__ == '__main__':
    unittest.main()
