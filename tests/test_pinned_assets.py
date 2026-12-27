"""Tests for pinned asset verification, import binding, mask limits, and worker entry points."""
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / 'reader') not in sys.path:
    sys.path.insert(0, str(ROOT / 'reader'))


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _git_sha1(data: bytes) -> str:
    header = f'blob {len(data)}\0'.encode('ascii')
    return hashlib.sha1(header + data).hexdigest()


def _write_tree(folder: Path, files: dict[str, bytes]) -> None:
    for rel, data in files.items():
        target = folder / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)


def _try_symlink(link_path: Path, target_path: Path, is_dir: bool, test_case: unittest.TestCase) -> None:
    try:
        os.symlink(target_path, link_path, target_is_directory=is_dir)
    except OSError as exc:
        test_case.skipTest(f'Cannot create symlink in this environment: {exc}')


class PinnedTreeTests(unittest.TestCase):
    """pinned.verify_tree and pinned.git_blob_sha1."""

    def test_verify_tree_exact_set_sha256_and_git_sha1(self):
        import pinned

        a_bytes = b'alpha'
        b_bytes = b'beta-content'
        self.assertEqual(pinned.git_blob_sha1(b_bytes), _git_sha1(b_bytes))

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {'a.txt': a_bytes, 'sub/b.bin': b_bytes})
            expected = {
                'a.txt': {'sha256': _sha256(a_bytes), 'bytes': len(a_bytes)},
                'sub/b.bin': {'gitSha1': _git_sha1(b_bytes), 'bytes': len(b_bytes)},
            }
            pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_extra_file(self):
        import pinned

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {
                'a.txt': a_bytes,
                'utils/__pycache__/textblock.cpython-312.pyc': b'pyc',
            })
            expected = {'a.txt': {'sha256': _sha256(a_bytes)}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_missing_file(self):
        import pinned

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {'a.txt': a_bytes})
            expected = {
                'a.txt': {'sha256': _sha256(a_bytes)},
                'missing.txt': {'sha256': _sha256(b'missing')},
            }
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_changed_byte(self):
        import pinned

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {'a.txt': b'alphA'})
            expected = {'a.txt': {'sha256': _sha256(a_bytes)}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_size_mismatch(self):
        import pinned

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {'a.txt': b'ab'})
            expected = {'a.txt': {'sha256': _sha256(b'a'), 'bytes': 1}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_git_sha1_mismatch(self):
        import pinned

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / 'bundle'
            _write_tree(folder, {'a.txt': b'wrong'})
            expected = {'a.txt': {'gitSha1': _git_sha1(b'right')}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_symlink_inside_folder(self):
        import pinned

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / 'outside.txt'
            outside.write_bytes(a_bytes)
            folder = root / 'bundle'
            folder.mkdir()
            _try_symlink(folder / 'a.txt', outside, False, self)
            expected = {'a.txt': {'sha256': _sha256(a_bytes)}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, folder, expected)

    def test_verify_tree_rejects_symlink_in_parent_between_root_and_folder(self):
        import pinned

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            real_dir = root / 'real_dir'
            _write_tree(real_dir, {'a.txt': a_bytes})
            link_parent = root / 'parent_link'
            _try_symlink(link_parent, real_dir, True, self)
            expected = {'a.txt': {'sha256': _sha256(a_bytes)}}
            with self.assertRaises(ValueError):
                pinned.verify_tree(root, link_parent, expected)

    @unittest.skipUnless(sys.platform == 'win32', 'Windows-only junction test')
    def test_verify_tree_rejects_windows_junction_inside_and_in_parent(self):
        import _winapi
        import pinned

        if not hasattr(_winapi, 'CreateJunction'):
            self.skipTest('_winapi.CreateJunction is not available in this Python build')

        a_bytes = b'alpha'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # 1. Junction inside the pinned folder
            outside = root / 'outside_dir'
            _write_tree(outside, {'a.txt': a_bytes})
            folder = root / 'bundle'
            folder.mkdir()
            inner_link = folder / 'sub'
            _winapi.CreateJunction(str(outside), str(inner_link))
            try:
                expected_inner = {'sub/a.txt': {'sha256': _sha256(a_bytes)}}
                with self.assertRaises(ValueError):
                    pinned.verify_tree(root, folder, expected_inner)
            finally:
                os.rmdir(inner_link)

            # 2. Junction in a parent between root and the pinned folder
            real_dir = root / 'real_dir'
            _write_tree(real_dir, {'nested/a.txt': a_bytes})
            parent_link = root / 'parent_link'
            _winapi.CreateJunction(str(real_dir), str(parent_link))
            try:
                expected_parent = {'a.txt': {'sha256': _sha256(a_bytes)}}
                with self.assertRaises(ValueError):
                    pinned.verify_tree(root, parent_link / 'nested', expected_parent)
            finally:
                os.rmdir(parent_link)


class PinnedFileTests(unittest.TestCase):
    """pinned.verify_file."""

    def test_verify_file_returns_exact_bytes(self):
        import pinned

        payload = b'pinned-model-bytes'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / 'sub' / 'model.bin'
            target.parent.mkdir(parents=True)
            target.write_bytes(payload)
            got = pinned.verify_file(root, target, len(payload), _sha256(payload))
            self.assertEqual(got, payload)

    def test_verify_file_size_mismatch_refuses_without_opening(self):
        import pinned

        payload = b'12345'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / 'model.bin'
            target.write_bytes(payload)

            def fail_open(*_args, **_kwargs):
                raise AssertionError('File must not be opened when size mismatches')

            with (
                mock.patch('builtins.open', side_effect=fail_open),
                mock.patch.object(Path, 'open', side_effect=fail_open),
                mock.patch.object(Path, 'read_bytes', side_effect=fail_open),
            ):
                with self.assertRaises(ValueError):
                    pinned.verify_file(root, target, len(payload) + 1, _sha256(payload))


class PinnedImportCheckTests(unittest.TestCase):
    """pinned.check_imports."""

    def setUp(self):
        self._added_modules = []

    def tearDown(self):
        for name in self._added_modules:
            sys.modules.pop(name, None)

    def _register_fake_module(self, name: str, file_path: Path | None) -> None:
        mod = types.ModuleType(name)
        if file_path is not None:
            mod.__file__ = str(file_path)
        sys.modules[name] = mod
        self._added_modules.append(name)

    def test_check_imports_outside_inside_and_absent(self):
        import pinned

        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / 'vendor'
            folder.mkdir()
            outside = Path(tmp) / 'elsewhere' / 'utils.py'
            inside = folder / 'utils' / '__init__.py'

            # Absent -> ok
            pinned.check_imports(folder, ['_test_absent_mod'])

            # Inside -> ok
            self._register_fake_module('_test_inside_mod', inside)
            pinned.check_imports(folder, ['_test_inside_mod'])

            # Outside -> ValueError
            self._register_fake_module('_test_outside_mod', outside)
            with self.assertRaises(ValueError):
                pinned.check_imports(folder, ['_test_outside_mod'])


def _make_fake_cv2():
    import numpy as np

    fake_net = mock.MagicMock()
    fake_net.getUnconnectedOutLayersNames.return_value = ['blk', 'seg', 'det']
    fake_cv2 = types.ModuleType('cv2')
    fake_cv2.setNumThreads = mock.MagicMock()
    fake_cv2.dnn = types.SimpleNamespace(
        DNN_BACKEND_OPENCV=0,
        DNN_TARGET_CPU=0,
        readNetFromONNX=mock.MagicMock(return_value=fake_net),
        blobFromImage=mock.MagicMock(return_value=b''),
        NMSBoxes=mock.MagicMock(return_value=[]),
    )
    fake_cv2.resize = lambda img, size: img
    fake_cv2.imencode = lambda ext, img: (
        True,
        np.frombuffer(b'\x89PNG\r\n\x1a\n' + b'\x00' * 32, dtype=np.uint8),
    )
    return fake_cv2


class CtdPinnedTests(unittest.TestCase):
    """CTDAdapter refuses unpinned vendor, vendorPath, model hash, and pre-existing sys.modules."""

    def setUp(self):
        self._orig_sys_path = list(sys.path)
        self._modules_to_clear = [
            'utils',
            'utils.imgproc_utils',
            'utils.db_utils',
            'utils.textblock',
            '_ctd_probe_recorder',
        ]
        for name in self._modules_to_clear:
            sys.modules.pop(name, None)

    def tearDown(self):
        sys.path[:] = self._orig_sys_path
        for name in self._modules_to_clear:
            sys.modules.pop(name, None)

    def _setup_ctd_root(self, root: Path, vendor_files_content: dict[str, bytes], model_bytes: bytes):
        vendor = root / '.runtime/ctd/vendor'
        _write_tree(vendor, vendor_files_content)
        model_path = root / '.runtime/ctd/comictextdetector.onnx'
        model_path.parent.mkdir(parents=True, exist_ok=True)
        model_path.write_bytes(model_bytes)

        lock = {
            'revision': 'rev-ctd-1',
            'modelSha256': _sha256(model_bytes),
            'modelBytes': len(model_bytes),
            'vendorFiles': {k: _sha256(v) for k, v in vendor_files_content.items()},
        }
        (root / 'reader').mkdir(parents=True, exist_ok=True)
        (root / 'reader/ctd-lock.json').write_text(json.dumps(lock), encoding='utf-8')

        manifest = {
            'revision': 'rev-ctd-1',
            'modelSha256': _sha256(model_bytes),
            'modelPath': str(model_path),
            'vendorPath': str(vendor),
        }
        return vendor, model_path, lock, manifest

    def _minimal_vendor_files(self, recorder_mod_name: str | None = None) -> dict[str, bytes]:
        init_py = b''
        if recorder_mod_name:
            init_py = f'import {recorder_mod_name}\n{recorder_mod_name}.executed.append("utils")\n'.encode('utf-8')
        return {
            'utils/__init__.py': init_py,
            'utils/imgproc_utils.py': b'def letterbox(img, **kw): return img, 1.0, (0, 0)\n',
            'utils/db_utils.py': b'class SegDetectorRepresenter:\n    def __init__(self, thresh=0.3): pass\n',
            'utils/textblock.py': b'def group_output(*a, **kw): return []\n',
        }

    def test_ctd_refuses_extra_pyc_vendor_path_and_manifest_hash_mismatch(self):
        import ctd_adapter

        model_bytes = b'ctd-onnx-model'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            vendor, model_path, _lock, manifest = self._setup_ctd_root(
                root, self._minimal_vendor_files(), model_bytes
            )

            with (
                mock.patch.dict(sys.modules, {'cv2': _make_fake_cv2()}),
                mock.patch.object(ctd_adapter, 'ROOT', root),
                mock.patch.object(ctd_adapter, 'references', return_value={'ctd': manifest}),
            ):
                # 1. Extra .pyc inside vendor -> ValueError
                pyc = vendor / 'utils/__pycache__/textblock.cpython-312.pyc'
                pyc.parent.mkdir(parents=True, exist_ok=True)
                pyc.write_bytes(b'bad-pyc')
                with self.assertRaises(ValueError):
                    ctd_adapter.CTDAdapter()
                pyc.unlink()

                # 2. vendorPath pointing elsewhere -> ValueError
                elsewhere = root / 'elsewhere'
                elsewhere.mkdir()
                bad_vendor_manifest = {**manifest, 'vendorPath': str(elsewhere)}
                with mock.patch.object(ctd_adapter, 'references', return_value={'ctd': bad_vendor_manifest}):
                    with self.assertRaises(ValueError):
                        ctd_adapter.CTDAdapter()

                # 3. Model hash matches model-assets.json ctd.modelSha256 but NOT lock's modelSha256 -> ValueError
                alt_bytes = b'other-onnx-mod'  # same length as model_bytes
                model_path.write_bytes(alt_bytes)
                alt_manifest = {**manifest, 'modelSha256': _sha256(alt_bytes)}
                with mock.patch.object(ctd_adapter, 'references', return_value={'ctd': alt_manifest}):
                    with self.assertRaises(ValueError):
                        ctd_adapter.CTDAdapter()

    def test_ctd_refuses_preexisting_utils_before_any_vendor_file_runs(self):
        import ctd_adapter

        recorder = types.ModuleType('_ctd_probe_recorder')
        recorder.executed = []
        sys.modules['_ctd_probe_recorder'] = recorder

        model_bytes = b'ctd-onnx-model'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _vendor, _model_path, _lock, manifest = self._setup_ctd_root(
                root, self._minimal_vendor_files('_ctd_probe_recorder'), model_bytes
            )
            outside_utils = types.ModuleType('utils')
            outside_utils.__file__ = str(root / 'outside/utils/__init__.py')

            with (
                mock.patch.dict(sys.modules, {'cv2': _make_fake_cv2(), 'utils': outside_utils}),
                mock.patch.object(ctd_adapter, 'ROOT', root),
                mock.patch.object(ctd_adapter, 'references', return_value={'ctd': manifest}),
            ):
                with self.assertRaises(ValueError):
                    ctd_adapter.CTDAdapter()
                self.assertEqual(recorder.executed, [], 'Vendor code executed before import binding check')

    def test_ctd_namespace_utils_beats_decoy_package_on_sys_path(self):
        import ctd_adapter

        recorder = types.ModuleType('_ctd_probe_recorder')
        recorder.executed = []
        sys.modules['_ctd_probe_recorder'] = recorder

        vendor_files = {
            'utils/imgproc_utils.py': b'def letterbox(img, **kw): return img, 1.0, (0, 0)\n',
            'utils/db_utils.py': b'class SegDetectorRepresenter:\n    def __init__(self, thresh=0.3): pass\n',
            'utils/textblock.py': b'def group_output(*a, **kw): return []\n',
        }
        model_bytes = b'ctd-onnx-model'
        with (
            tempfile.TemporaryDirectory() as tmp,
            tempfile.TemporaryDirectory() as decoy_tmp,
        ):
            root = Path(tmp)
            decoy_root = Path(decoy_tmp)
            vendor, _model_path, _lock, manifest = self._setup_ctd_root(root, vendor_files, model_bytes)
            _write_tree(
                decoy_root,
                {'utils/__init__.py': b'import _ctd_probe_recorder\n_ctd_probe_recorder.executed.append("decoy")\n'},
            )
            sys.path.append(str(decoy_root))

            with (
                mock.patch.dict(sys.modules, {'cv2': _make_fake_cv2()}),
                mock.patch.object(ctd_adapter, 'ROOT', root),
                mock.patch.object(ctd_adapter, 'references', return_value={'ctd': manifest}),
            ):
                adapter = ctd_adapter.CTDAdapter()
                self.assertEqual(recorder.executed, [], 'Decoy regular package utils/__init__.py was executed')
                self.assertIn('utils', sys.modules)
                self.assertEqual(
                    [Path(p).resolve() for p in sys.modules['utils'].__path__],
                    [(vendor / 'utils').resolve()],
                )
                for mod_name in ('utils.imgproc_utils', 'utils.db_utils', 'utils.textblock'):
                    self.assertTrue(Path(sys.modules[mod_name].__file__).resolve().is_relative_to(vendor.resolve()))
                self.assertTrue(callable(adapter.letterbox))
                self.assertTrue(callable(adapter.group_output))


class CatalogOcrPinnedTests(unittest.TestCase):
    """(OCR): OcrAssets refuses extra file and pre-existing package in sys.modules."""

    def setUp(self):
        self._orig_sys_path = list(sys.path)
        self._modules_to_clear = [
            'manga_ocr_charspot_small',
            'manga_ocr_charspot_small.core',
            '_ocr_probe_recorder',
        ]
        for name in self._modules_to_clear:
            sys.modules.pop(name, None)

    def tearDown(self):
        sys.path[:] = self._orig_sys_path
        for name in self._modules_to_clear:
            sys.modules.pop(name, None)

    def _setup_ocr_root(self, root: Path, recorder_mod_name: str | None = None) -> Path:
        init_py = b''
        if recorder_mod_name:
            init_py = f'import {recorder_mod_name}\n{recorder_mod_name}.executed.append("ocr")\n'.encode('utf-8')
        files = {
            'config.json': json.dumps({'vocab': 'vocab.json', 'n_cls': 2}).encode('utf-8'),
            'vocab.json': b'["a", "b"]',
            'model-gpu.onnx': b'onnx',
            'manga_ocr_charspot_small/__init__.py': init_py,
            'manga_ocr_charspot_small/core.py': b'def load_vocab(p, n): return ["a", "b"]\n',
        }
        folder = root / '.runtime/ocr-models/charspot-small'
        _write_tree(folder, files)
        lock = {
            'schemaVersion': 1,
            'models': {
                'charspot-small': {
                    'name': 'CharSpot Small',
                    'revision': 'rev-1',
                    'repository': 'muscgab/manga-ocr-charspot-small',
                    'license': 'cc-by-nc-sa-4.0',
                    'graph': 'model-gpu.onnx',
                    'gpuCapacity': {'candidates': 128, 'characters': 64},
                    'files': {k: {'sha256': _sha256(v), 'bytes': len(v)} for k, v in files.items()},
                }
            },
        }
        (root / 'reader').mkdir(parents=True, exist_ok=True)
        (root / 'reader/ocr-catalog-lock.json').write_text(json.dumps(lock), encoding='utf-8')
        return folder

    def test_ocr_assets_refuses_extra_file(self):
        from ocr_catalog import OcrAssets

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = self._setup_ocr_root(root)
            extra = folder / 'manga_ocr_charspot_small/__pycache__/core.cpython-312.pyc'
            extra.parent.mkdir(parents=True, exist_ok=True)
            extra.write_bytes(b'extra')
            with self.assertRaises(ValueError):
                OcrAssets('charspot-small', root)

    def test_ocr_assets_refuses_preexisting_package_before_import(self):
        from ocr_catalog import OcrAssets

        recorder = types.ModuleType('_ocr_probe_recorder')
        recorder.executed = []
        sys.modules['_ocr_probe_recorder'] = recorder

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._setup_ocr_root(root, '_ocr_probe_recorder')
            outside_pkg = types.ModuleType('manga_ocr_charspot_small')
            outside_pkg.__file__ = str(root / 'outside/manga_ocr_charspot_small/__init__.py')

            with mock.patch.dict(sys.modules, {'manga_ocr_charspot_small': outside_pkg}):
                with self.assertRaises(ValueError):
                    OcrAssets('charspot-small', root)
                self.assertEqual(recorder.executed, [], 'OCR package executed before import binding check')


class MaskSizeLimitTests(unittest.TestCase):
    """CTD and PP detect(..., include_mask=True) omit pngBase64 and set maskTooLarge when over limit."""

    def test_ctd_detect_mask_too_large_and_normal(self):
        import numpy as np
        from PIL import Image
        import ctd_adapter
        import mask_limits

        adapter = ctd_adapter.CTDAdapter.__new__(ctd_adapter.CTDAdapter)
        adapter.cv = _make_fake_cv2()
        adapter.np = np
        adapter.letterbox = lambda rgb, new_shape=(1024, 1024), auto=False, stride=64: (rgb, 1.0, (0, 0))
        adapter.extract_lines = lambda _sz, _maps: ([np.zeros((0, 4, 2), dtype=np.float64)], [np.zeros((0,), dtype=np.float64)])
        adapter.group_output = lambda *a: []
        adapter.lock = threading.Lock()
        adapter.manifest = {'revision': 'rev-ctd'}
        adapter.names = ['blk', 'seg', 'det']
        fake_net = mock.MagicMock()
        fake_net.forward.return_value = [
            np.zeros((1, 0, 6), dtype=np.float32),
            np.zeros((1, 1, 32, 32), dtype=np.float32),
            np.zeros((1, 1, 32, 32), dtype=np.float32),
        ]
        adapter.net = fake_net

        image = Image.new('RGB', (32, 32), 'white')

        with mock.patch.object(mask_limits, 'MAX_MASK_PNG_BYTES', 4):
            small_res = adapter.detect(image, include_mask=True)
            self.assertNotIn('pngBase64', small_res['segmentation'])
            self.assertIs(small_res['segmentation'].get('maskTooLarge'), True)

        with mock.patch.object(mask_limits, 'MAX_MASK_PNG_BYTES', 8_000_000):
            normal_res = adapter.detect(image, include_mask=True)
            self.assertIn('pngBase64', normal_res['segmentation'])
            self.assertFalse(normal_res['segmentation'].get('maskTooLarge', False))

    def test_pp_detect_mask_too_large_and_normal(self):
        import numpy as np
        from PIL import Image
        import detector_catalog
        import mask_limits

        detector = detector_catalog.PPDetector.__new__(detector_catalog.PPDetector)
        detector.lock = threading.Lock()
        detector.settings = {'model': 'ppocrv6-small', 'device': 'cpu'}
        detector.assets = types.SimpleNamespace(entry={'revision': 'rev-pp', 'layoutRevision': 'pp-layout-mask-v3'})
        backend = types.SimpleNamespace(
            candidate=types.SimpleNamespace(backend='cpu'),
            polygons=lambda _img: {'boxes': np.zeros((0, 4, 2)), 'scores': np.zeros((0,))}
        )
        detector.engine = types.SimpleNamespace(
            run=lambda work: (work(backend), None),
            execution=lambda state=None: {
                'backend': 'pytorch',
                'device': 'cpu',
                'adapter': None,
                'precision': 'float32',
                'gpuLost': False,
            },
        )
        detector.layout = types.SimpleNamespace(
            is_degenerate=lambda *a: False,
            adapt=lambda _img, _d: {'regions': [], 'mask': np.zeros((32, 32), dtype=np.uint8)},
        )

        image = Image.new('RGB', (32, 32), 'white')

        with mock.patch.dict(sys.modules, {'cv2': _make_fake_cv2()}):
            with mock.patch.object(mask_limits, 'MAX_MASK_PNG_BYTES', 4):
                small_res = detector.detect(image, include_mask=True)
                self.assertNotIn('pngBase64', small_res['segmentation'])
                self.assertIs(small_res['segmentation'].get('maskTooLarge'), True)

            with mock.patch.object(mask_limits, 'MAX_MASK_PNG_BYTES', 8_000_000):
                normal_res = detector.detect(image, include_mask=True)
                self.assertIn('pngBase64', normal_res['segmentation'])
                self.assertFalse(normal_res['segmentation'].get('maskTooLarge', False))


def _choose_manga_ocr(root):
    choice = root / '.runtime/ocr/selection.json'
    choice.parent.mkdir(parents=True, exist_ok=True)
    choice.write_text(json.dumps({'schemaVersion': 1, 'model': 'manga-ocr', 'device': 'auto'}), encoding='utf-8')


class ServiceHardeningTests(unittest.TestCase):
    """service.parse_component, weights refusal, and pinned Manga OCR snapshot check."""

    def test_parse_component_accepts_only_ocr(self):
        import service

        self.assertEqual(service.parse_component(['--component', 'ocr']), 'ocr')
        for bad in ('detector', 'all'):
            with self.assertRaises(SystemExit):
                service.parse_component(['--component', bad])

    def test_reader_refuses_weights_key_in_model_assets_ocr(self):
        import ocr_catalog
        import service

        fake_torch = types.ModuleType('torch')
        fake_torch.set_num_threads = mock.MagicMock()
        fake_torch.cuda = types.SimpleNamespace(is_available=lambda: False)
        fake_manga_ocr = types.ModuleType('manga_ocr')
        fake_manga_ocr.MangaOcr = mock.MagicMock()

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            models = {
                'ocr': {
                    'path': str(root / 'snap'),
                    'revision': 'rev',
                    'weights': str(root / 'legacy.pt'),
                }
            }
            _choose_manga_ocr(root)
            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch, 'manga_ocr': fake_manga_ocr}),
                mock.patch.object(service, 'ROOT', root),
                mock.patch.object(ocr_catalog, 'ROOT', root),
                mock.patch.object(service, 'references', return_value={'reader': models}),
            ):
                with self.assertRaises(ValueError):
                    service.Reader('ocr')

    def _setup_manga_ocr_fixture(self, root: Path):
        calls = []

        def fake_manga_ocr_cls(*args, **kwargs):
            calls.append((args, kwargs))
            return mock.MagicMock()

        fake_torch = types.ModuleType('torch')
        fake_torch.set_num_threads = mock.MagicMock()
        fake_torch.cuda = types.SimpleNamespace(is_available=lambda: False)
        fake_manga_ocr = types.ModuleType('manga_ocr')
        fake_manga_ocr.MangaOcr = fake_manga_ocr_cls

        repo = 'kha-white/manga-ocr-base'
        revision = 'rev-ocr-1'
        snap_files = {
            'config.json': b'{"model":"test"}',
            'vocab.txt': b'a\nb\n',
        }
        ocr_lock = {
            'repo': repo,
            'revision': revision,
            'files': [
                {'name': name, 'bytes': len(data), 'sha256': _sha256(data)}
                for name, data in snap_files.items()
            ],
        }
        (root / 'reader').mkdir(parents=True, exist_ok=True)
        (root / 'reader/ocr-lock.json').write_text(json.dumps(ocr_lock), encoding='utf-8')
        snapshot = (
            root
            / '.runtime/model-cache'
            / ('models--' + repo.replace('/', '--'))
            / 'snapshots'
            / revision
        )
        _write_tree(snapshot, snap_files)
        _choose_manga_ocr(root)
        return calls, fake_torch, fake_manga_ocr, repo, revision, snap_files, snapshot

    def test_reader_refuses_ocr_path_not_matching_pinned_snapshot(self):
        import ocr_catalog
        import service

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            calls, fake_torch, fake_manga_ocr, repo, revision, snap_files, snapshot = (
                self._setup_manga_ocr_fixture(root)
            )
            wrong_path = (
                root
                / '.runtime/model-cache'
                / ('models--' + repo.replace('/', '--'))
                / 'snapshots'
                / 'wrong-rev'
            )
            _write_tree(wrong_path, snap_files)

            wrong_models = {'ocr': {'path': str(wrong_path), 'revision': revision}}
            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch, 'manga_ocr': fake_manga_ocr}),
                mock.patch.object(service, 'ROOT', root),
                mock.patch.object(ocr_catalog, 'ROOT', root),
                mock.patch.object(service, 'references', return_value={'reader': wrong_models}),
            ):
                with self.assertRaises(ValueError):
                    service.Reader('ocr')
                self.assertEqual(calls, [])

            pinned_models = {'ocr': {'path': str(snapshot), 'revision': revision}}
            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch, 'manga_ocr': fake_manga_ocr}),
                mock.patch.object(service, 'ROOT', root),
                mock.patch.object(ocr_catalog, 'ROOT', root),
                mock.patch.object(service, 'references', return_value={'reader': pinned_models}),
            ):
                reader = service.Reader('ocr')
                self.assertEqual(len(calls), 1)
                self.assertEqual(
                    Path(calls[0][1]['pretrained_model_name_or_path']).resolve(),
                    snapshot.resolve(),
                )
                self.assertIs(calls[0][1]['force_cpu'], True)
                self.assertIsNotNone(reader.ocr)

    def test_reader_refuses_tampered_or_extra_file_in_pinned_ocr_snapshot(self):
        import ocr_catalog
        import service

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            calls, fake_torch, fake_manga_ocr, _repo, revision, snap_files, snapshot = (
                self._setup_manga_ocr_fixture(root)
            )
            pinned_models = {'ocr': {'path': str(snapshot), 'revision': revision}}

            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch, 'manga_ocr': fake_manga_ocr}),
                mock.patch.object(service, 'ROOT', root),
                mock.patch.object(ocr_catalog, 'ROOT', root),
                mock.patch.object(service, 'references', return_value={'reader': pinned_models}),
            ):
                # (a) Extra file in the pinned snapshot -> ValueError, MangaOcr never called
                extra = snapshot / 'model.safetensors'
                extra.write_bytes(b'extra-weights')
                with self.assertRaises(ValueError):
                    service.Reader('ocr')
                self.assertEqual(calls, [])
                extra.unlink()

                # (b) One byte of a pinned file changed -> ValueError, MangaOcr never called
                (snapshot / 'config.json').write_bytes(b'{"model":"Test"}')
                self.assertEqual(len(b'{"model":"Test"}'), len(snap_files['config.json']))
                with self.assertRaises(ValueError):
                    service.Reader('ocr')
                self.assertEqual(calls, [])


if __name__ == '__main__':
    unittest.main()
