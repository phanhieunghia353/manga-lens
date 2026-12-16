# SPDX-License-Identifier: GPL-3.0-or-later
"""CTD ONNX adapter using upstream line extraction/grouping utilities.

Upstream: dmMaze/comic-text-detector; pinned source and LICENSE are retained in
.runtime/ctd/vendor by prepare_ctd.py. No Torch pickle checkpoints are loaded.
"""
import base64
import hashlib
import importlib
import importlib.machinery
import importlib.util
import json
import sys
import threading
from pathlib import Path, PurePosixPath
from ctd_layout import build_layout, usable_line, LAYOUT_REVISION
from text_style import style_blocks
from asset_paths import references
import mask_limits
import pinned

ROOT = Path(__file__).resolve().parents[1]


def _vendor_top_names(vendor_files):
    names = set()
    for rel in vendor_files:
        parts = PurePosixPath(rel).parts
        if not parts:
            continue
        if len(parts) == 1:
            if parts[0].endswith('.py'):
                stem = parts[0][:-3]
                if stem.isidentifier():
                    names.add(stem)
        elif rel.endswith('.py') and parts[0].isidentifier():
            names.add(parts[0])
    return sorted(names)


def _vendor_namespace_dirs(vendor_files):
    """Top-level vendor folders holding Python files but no __init__.py."""
    with_code, with_init = set(), set()
    for rel in vendor_files:
        parts = PurePosixPath(rel).parts
        if len(parts) > 1 and parts[0].isidentifier() and rel.endswith('.py'):
            with_code.add(parts[0])
            if len(parts) == 2 and parts[1] == '__init__.py':
                with_init.add(parts[0])
    return sorted(with_code - with_init)


class CTDAdapter:
    def __init__(self):
        import cv2
        import numpy as np
        self.cv, self.np = cv2, np
        folder = ROOT / '.runtime/ctd'
        assets = references()
        raw_manifest = assets['ctd'] if assets else json.loads((folder / 'manifest.json').read_text(encoding='utf-8'))
        if not isinstance(raw_manifest, dict):
            raise ValueError('CTD runtime manifest is invalid.')
        lock = json.loads((ROOT / 'reader/ctd-lock.json').read_text(encoding='utf-8'))
        if raw_manifest.get('revision') != lock['revision']:
            raise ValueError('CTD runtime does not match the pinned lock. Run setup-ctd.ps1.')

        expected_vendor = folder / 'vendor'
        vendor_path = raw_manifest.get('vendorPath')
        if not isinstance(vendor_path, str) or not vendor_path:
            raise ValueError('CTD vendor path is missing.')
        verified_vendor = pinned.verify_same_path(ROOT, Path(vendor_path), expected_vendor)
        vendor_files = lock.get('vendorFiles')
        if not isinstance(vendor_files, dict) or not vendor_files:
            raise ValueError('CTD lock is missing vendorFiles.')
        pinned.verify_tree(ROOT, expected_vendor, {p: {'sha256': h} for p, h in vendor_files.items()})

        top_names = _vendor_top_names(vendor_files)
        pinned.check_imports(verified_vendor, top_names)

        model_bytes_len = lock.get('modelBytes')
        if isinstance(model_bytes_len, bool) or not isinstance(model_bytes_len, int) or model_bytes_len < 0:
            raise ValueError('CTD lock is missing a valid modelBytes size.')
        expected_model = folder / 'comictextdetector.onnx'
        model_path = raw_manifest.get('modelPath')
        if not isinstance(model_path, str) or not model_path:
            raise ValueError('CTD model path is missing.')
        verified_model = pinned.verify_same_path(ROOT, Path(model_path), expected_model)
        model_bytes = pinned.verify_file(ROOT, expected_model, model_bytes_len, lock['modelSha256'])

        sys.dont_write_bytecode = True
        vendor_str = str(verified_vendor)
        if sys.path[:1] != [vendor_str]:
            sys.path.insert(0, vendor_str)
        # A vendor folder without __init__.py (`utils`) is a namespace package, and
        # Python prefers a regular package of the same name found LATER on sys.path.
        # Bind each such name to the verified folder before anything is imported.
        for name in _vendor_namespace_dirs(vendor_files):
            if name not in sys.modules:
                spec = importlib.machinery.ModuleSpec(name, None, is_package=True)
                spec.submodule_search_locations = [str(verified_vendor / name)]
                sys.modules[name] = importlib.util.module_from_spec(spec)
        imgproc_mod = importlib.import_module('utils.imgproc_utils')
        db_mod = importlib.import_module('utils.db_utils')
        textblock_mod = importlib.import_module('utils.textblock')
        pinned.check_imports(verified_vendor, top_names)
        for mod in (imgproc_mod, db_mod, textblock_mod):
            mod_file = getattr(mod, '__file__', None)
            if not mod_file or not Path(mod_file).resolve().is_relative_to(verified_vendor):
                raise ValueError(f'CTD vendor module loaded from unexpected location: {mod.__name__}')

        self.manifest = {
            'revision': lock['revision'],
            'modelSha256': lock['modelSha256'],
            'modelPath': str(verified_model),
            'vendorPath': vendor_str,
        }
        self.letterbox = imgproc_mod.letterbox
        self.extract_lines = db_mod.SegDetectorRepresenter(thresh=.3)
        self.group_output = textblock_mod.group_output
        cv2.setNumThreads(4)
        # OpenCV's Windows filename API fails for non-ASCII installation paths.
        self.net = cv2.dnn.readNetFromONNX(np.frombuffer(model_bytes, dtype=np.uint8))
        self.net.setPreferableBackend(cv2.dnn.DNN_BACKEND_OPENCV)
        self.net.setPreferableTarget(cv2.dnn.DNN_TARGET_CPU)
        self.names = self.net.getUnconnectedOutLayersNames()
        self.lock = threading.Lock()

    def health(self):
        return {
            'service': 'manga-lens-ctd',
            'contractVersion': '1',
            'ready': True,
            'experimental': True,
            'backend': 'opencv-dnn-cpu',
            'execution': {'backend': 'opencv-dnn', 'device': 'cpu'},
            'languages': ['ja'],
            'layoutRevision': LAYOUT_REVISION,
            'revision': self.manifest['revision'],
            'modelSha256': self.manifest['modelSha256'],
        }

    def detect(self, image, include_mask=False):
        cv, np = self.cv, self.np
        rgb = np.asarray(image.convert('RGB'))
        height, width = rgb.shape[:2]
        prepared, _, (dw, dh) = self.letterbox(rgb, new_shape=(1024, 1024), auto=False, stride=64)
        with self.lock:
            self.net.setInput(cv.dnn.blobFromImage(prepared, 1 / 255., (1024, 1024)))
            outputs = dict(zip(self.names, self.net.forward(self.names)))
            raw, mask, maps = outputs['blk'], outputs['seg'], outputs['det']
            if mask.shape[1] == 2:
                mask, maps = maps, mask
            if not (np.isfinite(mask).all() and np.isfinite(maps).all()):
                raise ValueError('CTD returned non-finite text maps.')
            pred = raw[0]
            if not np.isfinite(pred).all():
                raise ValueError('CTD returned non-finite text blocks.')
            classes = pred[:, 5:].argmax(1)
            scores = pred[:, 4] * pred[:, 5:].max(1)
            xywh = pred[:, :4].copy()
            xywh[:, :2] -= xywh[:, 2:] / 2
            selected = []
            for cls in range(pred.shape[1] - 5):
                eligible = np.flatnonzero((scores > .4) & (classes == cls))
                if len(eligible):
                    kept = np.asarray(
                        cv.dnn.NMSBoxes(xywh[eligible].tolist(), scores[eligible].tolist(), .4, .35)
                    ).reshape(-1)
                    selected.extend(eligible[kept].tolist())
            selected = np.asarray(selected, dtype=int)
            boxes = xywh[selected].copy()
            boxes[:, 2:] += boxes[:, :2]
            boxes[:, [0, 2]] *= width / (1024 - dw)
            boxes[:, [1, 3]] *= height / (1024 - dh)
            boxes[:, [0, 2]] = np.clip(boxes[:, [0, 2]], 0, width)
            boxes[:, [1, 3]] = np.clip(boxes[:, [1, 3]], 0, height)
            mask = (mask.squeeze() * 255).astype(np.uint8)
            mask = cv.resize(mask[:1024 - dh, :1024 - dw], (width, height))
            polygons, confidence = self.extract_lines(1024, maps)
            # Every line, kept or not by its confidence, is checked first: filtering must not
            # hide a malformed answer.
            lines, line_scores = np.asarray(polygons[0], np.float64), np.asarray(confidence[0], np.float64)
            if (lines.ndim != 3 or lines.shape[1:] != (4, 2) or line_scores.shape != (len(lines),)
                    or not (np.isfinite(lines).all() and np.isfinite(line_scores).all())):
                raise ValueError('CTD line must be a finite quadrilateral.')
            polygons = lines[line_scores > .6]
            polygons[:, :, 0] *= width / (1024 - dw)
            polygons[:, :, 1] *= height / (1024 - dh)
            # Grouping measures each line (a line of no width divides by zero there), so a
            # line with no usable shape is dropped before it: measured on the page before
            # the cast to whole pixels (which can turn under 1 px² into 1 px²), then again
            # after it, and once more after grouping below.
            usable = lambda rows: rows[
                [usable_line(p, width, height) is not None for p in rows.tolist()]
            ].reshape(-1, 4, 2)
            polygons = usable(usable(polygons).astype(np.int32))
            blocks = self.group_output(
                (boxes.astype(np.int32), classes[selected], scores[selected]),
                polygons, width, height, mask,
            )
            # A line with no usable shape is dropped before its ink is read: it must not
            # give its ink to the lines beside it.
            styled = style_blocks(
                [
                    {
                        'xyxy': list(map(int, b.xyxy)),
                        'vertical': bool(b.vertical),
                        'lines': [
                            line
                            for line in b.lines_array().tolist()
                            if usable_line(line, width, height) is not None
                        ],
                    }
                    for b in blocks
                ],
                rgb,
                mask,
            )
            result = build_layout(styled, width, height)
        result['segmentation'] = {
            'available': True,
            'width': width,
            'height': height,
            'foregroundPixels': int((mask >= 128).sum()),
            'sha256': hashlib.sha256(mask.tobytes()).hexdigest(),
        }
        if include_mask:
            ok, encoded = cv.imencode('.png', mask)
            if not ok:
                raise ValueError('Cannot encode CTD mask.')
            png_bytes = encoded.tobytes()
            if len(png_bytes) > mask_limits.MAX_MASK_PNG_BYTES:
                result['segmentation']['maskTooLarge'] = True
            else:
                result['segmentation']['pngBase64'] = base64.b64encode(png_bytes).decode('ascii')
        result['detector'] = {
            'id': 'ctd-onnx',
            'revision': self.manifest['revision'],
            'layoutRevision': LAYOUT_REVISION,
            'experimental': True,
        }
        return result
