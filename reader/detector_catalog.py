"""Pinned app-owned text detectors: PP-OCRv6 small (default) or CTD. One active detector per worker."""
import base64
import hashlib
import importlib
import json
import math
from pathlib import Path
import threading
from types import SimpleNamespace
import mask_limits
import pinned

ROOT = Path(__file__).resolve().parents[1]
MODELS = ('ppocrv6-small', 'ctd')
DEFAULT = {'schemaVersion': 1, 'model': 'ppocrv6-small', 'device': 'auto'}
MAX_LINES_PER_REGION = 128  # crates/core/src/contracts.rs rejects larger regions


def digest(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def catalog(root=None):
    base = ROOT if root is None else Path(root)
    return json.loads((base / 'reader/detector-catalog-lock.json').read_text(encoding='utf-8'))


def validate_settings(value):
    if (not isinstance(value, dict) or set(value) != {'schemaVersion', 'model', 'device'} or value['schemaVersion'] != 1
            or value['model'] not in MODELS or value['device'] not in ('auto', 'cpu', 'gpu')):
        raise ValueError('Cấu hình detector không hợp lệ. Chọn lại bộ tìm chữ trong app.')
    if value['model'] == 'ctd' and value['device'] == 'gpu':
        raise ValueError('CTD chỉ chạy CPU. Chọn Tự động/CPU hoặc dùng PP-OCRv6 small cho GPU.')
    return dict(value)


def selection(root=None):
    base = ROOT if root is None else Path(root)
    file = base / '.runtime/detector/selection.json'
    if not file.exists():
        return dict(DEFAULT)
    if file.stat().st_size > 4096:
        raise ValueError('Cấu hình detector quá lớn.')
    return validate_settings(json.loads(file.read_text(encoding='utf-8-sig')))


def split_large_regions(regions):
    """Keep every line: regions over the contract limit become consecutive siblings in reading order."""
    output = []
    for region in regions:
        lines = region['textLines']
        if len(lines) <= MAX_LINES_PER_REGION:
            output.append(region)
            continue
        for part, start in enumerate(range(0, len(lines), MAX_LINES_PER_REGION)):
            chunk = lines[start:start + MAX_LINES_PER_REGION]
            xs = [p[0] for line in chunk for p in line['polygon']]
            ys = [p[1] for line in chunk for p in line['polygon']]
            x0, y0 = max(0., float(min(xs))), max(0., float(min(ys)))
            output.append({
                **region,
                'id': f"{region['id']}-{part+1}",
                'textLines': chunk,
                'box': [x0, y0, min(1000., float(max(xs))) - x0, min(1000., float(max(ys))) - y0],
            })
    return output


class PPAssets:
    def __init__(self, root=None):
        raw_root = ROOT if root is None else Path(root)
        self.entry = catalog(raw_root)['models']['ppocrv6-small']
        raw_folder = raw_root / '.runtime/detector-models/ppocrv6-small'
        pinned.verify_tree(raw_root, raw_folder, self.entry['files'])
        if self.entry['gpuGraph'] not in self.entry['files']:
            raise ValueError('Detector PP graph không nằm trong danh sách ghim.')
        self.root = raw_root.resolve()
        self.folder = raw_folder.resolve()
        self.graph = self.folder / self.entry['gpuGraph']


class PPBackend:
    """PyTorch on CPU (reference path) or the pinned ONNX graph on DirectML with no CPU graph fallback."""
    def __init__(self, assets, candidate, ort, output):
        import torch
        from transformers import AutoImageProcessor, AutoModelForObjectDetection
        self.assets, self.candidate, self.torch, self.ort, self.output = assets, candidate, torch, ort, Path(output)
        self.processor = AutoImageProcessor.from_pretrained(
            assets.folder, local_files_only=True, trust_remote_code=False
        )
        self.model = self.session = None
        if candidate.backend == 'cpu':
            self.model = AutoModelForObjectDetection.from_pretrained(
                assets.folder, local_files_only=True, trust_remote_code=False, use_safetensors=True
            ).eval()
        elif candidate.backend != 'directml':
            raise ValueError('Unsupported PP backend')
        state = importlib.import_module('onnxruntime.capi.onnxruntime_pybind11_state')
        self.runtime_errors = tuple(
            getattr(state, n)
            for n in ('Fail', 'InvalidArgument', 'InvalidGraph', 'NotImplemented', 'RuntimeException', 'EPFail')
        )
        self.evidence = None

    def _open_session(self, profile_prefix):
        from ocr_gpu_helpers import create_session
        from ocr_device_selection import BackendUnavailable
        try:
            return create_session(
                self.ort, self.assets.graph, 'directml', profile_prefix,
                device_id=self.candidate.device_index, threads=4, allow_cpu_nodes=False,
            )
        except (ValueError, RuntimeError, *self.runtime_errors) as error:
            raise BackendUnavailable(f'directml: {type(error).__name__}: {error}') from error

    def polygons(self, image):
        from ocr_device_selection import BackendUnavailable
        with self.torch.inference_mode():
            batch = self.processor(images=image, return_tensors='pt')
            if self.model is not None:
                outputs = self.model(**batch)
            else:
                try:
                    prediction = self.session.run(None, {'pixel_values': batch['pixel_values'].numpy()})[0]
                except self.runtime_errors as error:
                    raise BackendUnavailable(f'directml: {type(error).__name__}: {error}') from error
                outputs = SimpleNamespace(last_hidden_state=self.torch.from_numpy(prediction))
            return self.processor.post_process_object_detection(
                outputs, target_sizes=batch['target_sizes'], **self.assets.entry['postprocess']
            )[0]

    def preflight(self):
        from PIL import Image, ImageDraw
        from ocr_gpu_helpers import finish_profile
        from ocr_device_selection import BackendUnavailable
        probe = Image.new('RGB', (256, 256), 'white')
        ImageDraw.Draw(probe).rectangle([96, 40, 120, 210], fill='black')
        if self.candidate.backend == 'cpu':
            self.polygons(probe)
            return
        self.output.mkdir(parents=True, exist_ok=True)
        self.session = self._open_session(self.output / 'preflight')
        self.polygons(probe)
        path, evidence = finish_profile(self.session, 'directml')
        path.unlink(missing_ok=True)
        if evidence['execution'] != 'gpu-provider-observed':
            raise BackendUnavailable('DirectML chưa chạy toàn bộ graph PP trên GPU (' + evidence['execution'] + ').')
        self.evidence = evidence
        self.session = self._open_session(None)

    def close(self):
        self.session = self.model = None


class PPDetector:
    def __init__(self, settings, root=None):
        base = ROOT if root is None else Path(root)
        import onnxruntime as ort
        from ocr_backend import discover_hardware
        from ocr_device_selection import select_backend
        import pp_layout
        self.settings, self.layout, self.lock = settings, pp_layout, threading.Lock()
        self.assets = PPAssets(base)
        hardware = (
            {
                'adapters': [],
                'cudaDevices': [],
                'providers': ort.get_available_providers(),
                'notes': ['Chọn CPU: không khởi tạo/thăm dò GPU.'],
            }
            if settings['device'] == 'cpu'
            else discover_hardware(ort)
        )
        # PP has no native CUDA backend here; NVIDIA uses the shared DirectML path.
        hardware = {**hardware, 'cudaDevices': []}
        output = base / '.runtime/detector/diagnostics'
        factory = lambda candidate: PPBackend(
            self.assets, candidate, ort, output / (candidate.backend + '-' + str(candidate.device_index))
        )
        self._open = lambda device: select_backend(
            'ppocrv6-small', device, hardware['adapters'], [], hardware['providers'], factory
        )
        self._use(*self._open(settings['device']))

    def _use(self, backend, info):
        self.backend, self.info = backend, info
        candidate = backend.candidate
        self.execution = {
            'backend': 'pytorch' if candidate.backend == 'cpu' else 'directml',
            'device': 'cpu' if candidate.backend == 'cpu' else 'gpu',
            'adapter': candidate.as_dict(),
            'precision': 'float32',
        }

    def _polygons(self, image):
        """When the GPU fails under Tự động, the CPU takes its place until the next start."""
        from ocr_device_selection import BackendUnavailable, log
        try:
            return self.backend.polygons(image)
        except BackendUnavailable as error:
            if self.settings['device'] != 'auto' or self.backend.candidate.backend == 'cpu':
                raise
            log(f'Detector: the GPU failed ({error}).')
        gpu, opened = self.backend, self._open('cpu')
        self._use(*opened)
        gpu.close()
        return self.backend.polygons(image)

    def detect(self, image, include_mask=False):
        import numpy as np
        import cv2
        with self.lock:
            result = self._polygons(image)
            execution = self.execution  # Of this page: a later one may change it.
            lines = []
            boxes, scores = result['boxes'].tolist(), result['scores'].tolist()
            # Checked for every line before any is dropped, with adapt's rule for a confidence.
            if (
                len(boxes) != len(scores)
                or not all(isinstance(v, (int, float)) and math.isfinite(v) and 0 <= v <= 1 for v in scores)
            ):
                raise ValueError('PP trả đa giác không hợp lệ.')
            for index, (polygon, score) in enumerate(zip(boxes, scores)):
                if (not polygon or len(polygon) != 4 or any(not isinstance(p, list) or len(p) != 2 for p in polygon)
                        or not all(math.isfinite(float(v)) for p in polygon for v in p)):
                    raise ValueError('PP trả đa giác không hợp lệ.')
                xs = [max(0., min(image.width, float(p[0]))) for p in polygon]
                ys = [max(0., min(image.height, float(p[1]))) for p in polygon]
                if max(xs) <= min(xs) or max(ys) <= min(ys):
                    continue
                normalized = [[x / image.width * 1000, y / image.height * 1000] for x, y in zip(xs, ys)]
                # No usable shape (as when its corners are clamped onto the page edge): dropped
                # like a zero-size line, by the very rule adapt applies, not failing the page.
                if self.layout.is_degenerate(normalized, image.width, image.height):
                    continue
                lines.append({'id': f'p{index+1}', 'confidence': float(score), 'polygon': normalized})
            layout = self.layout.adapt(image, {'regions': lines})
        mask = layout['mask']
        output = {
            'regions': split_large_regions(layout['regions']),
            'segmentation': {
                'available': True,
                'width': image.width,
                'height': image.height,
                'foregroundPixels': int((mask >= 128).sum()),
                'sha256': hashlib.sha256(mask.tobytes()).hexdigest(),
            },
            'detector': {
                'id': 'ppocrv6-small',
                'revision': self.assets.entry['revision'],
                'layoutRevision': self.assets.entry['layoutRevision'],
                'experimental': False,
            },
            'execution': execution,
        }
        if include_mask:
            ok, encoded = cv2.imencode('.png', mask)
            if not ok:
                raise ValueError('Không mã hóa được mask PP.')
            png_bytes = encoded.tobytes()
            if len(png_bytes) > mask_limits.MAX_MASK_PNG_BYTES:
                output['segmentation']['maskTooLarge'] = True
            else:
                output['segmentation']['pngBase64'] = base64.b64encode(png_bytes).decode('ascii')
        return output

    def health(self):
        entry = self.assets.entry
        return {
            'service': 'manga-lens-ctd',
            'contractVersion': '1',
            'ready': True,
            'experimental': False,
            'languages': ['ja'],
            'layoutRevision': entry['layoutRevision'],
            'revision': entry['revision'],
            'execution': self.execution,
            'detector': {
                'model': 'ppocrv6-small',
                'name': entry['name'],
                'revision': entry['revision'],
                'license': entry['license'],
                'requestedDevice': self.settings['device'],
                'execution': self.execution,
                'fallbackReason': self.info.get('fallbackReason'),
            },
        }


class CTDDetector:
    """Existing CTD adapter, CPU only; health also reports the catalog choice."""
    def __init__(self, settings):
        from ctd_adapter import CTDAdapter
        self.settings, self.adapter = settings, CTDAdapter()
        self.execution = {'backend': 'opencv-dnn', 'device': 'cpu'}

    def detect(self, image, include_mask=False):
        return {**self.adapter.detect(image, include_mask=include_mask), 'execution': self.execution}

    def health(self):
        value = self.adapter.health()
        fallback = 'CTD chỉ chạy CPU.' if self.settings['device'] == 'auto' else None
        return {
            **value,
            'detector': {
                'model': 'ctd',
                'name': 'CTD',
                'revision': value['revision'],
                'license': 'GPL-3.0',
                'requestedDevice': self.settings['device'],
                'execution': self.execution,
                'fallbackReason': fallback,
            },
        }


def load_detector(settings=None, root=None):
    base = ROOT if root is None else Path(root)
    settings = validate_settings(settings or selection(base))
    return PPDetector(settings, base) if settings['model'] == 'ppocrv6-small' else CTDDetector(settings)
