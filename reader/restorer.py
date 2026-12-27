"""Local LaMa patches: preserve every original pixel outside the glyph mask."""
import base64
import io
import json
import math
import threading
from pathlib import Path
import cv2
import numpy as np
from PIL import Image
from asset_paths import restorer_path
from line_crops import validate_text_lines
from regions import recognition_boxes
import pinned
from ocr_device_selection import BackendUnavailable, log
from restorer_backend import MAX_SIDE, open_backend

ROOT = Path(__file__).resolve().parents[1]
MAX_PATCHES = 300  # crates/core/src/contracts.rs MAX_REGIONS


def restoration_regions(data):
    """The regions to erase and the regions to keep of a /restore request.
    Regions to erase need text line polygons; a region to keep (text OCR could
    not read) may have only its box."""
    regions, keep = data.get('regions'), data.get('keepRegions', [])
    if not isinstance(regions, list) or not isinstance(keep, list) or len(regions) + len(keep) > 300:
        raise ValueError('Invalid restoration regions.')
    lines = 0
    for region in regions:
        if not isinstance(region, dict) or not validate_text_lines(region):
            raise ValueError('Restoration requires text line polygons.')
        lines += len(region['textLines'])
    for region in keep:
        if not isinstance(region, dict):
            raise ValueError('Invalid regions to keep.')
        kept = validate_text_lines(region)
        if kept is None:
            recognition_boxes({'box': region.get('box')})
        else:
            lines += len(kept)
    # As the engine: at most 300 regions and 2000 text lines on a page.
    if lines > 2000:
        raise ValueError('Too many text lines to restore.')
    return regions, keep


def line_window(polygon, width, height):
    """A line's pixel corners, its brush (scaled with the detected font, so tiny
    text does not erase nearby drawing with a page-wide radius) and the part of
    the page its widened mask can reach."""
    points = np.asarray([[round(p[0] * width / 1000), round(p[1] * height / 1000)] for p in polygon], np.int32)
    thickness = min(np.linalg.norm(points[1] - points[0]), np.linalg.norm(points[3] - points[0]))
    radius = max(1, min(8, round(float(thickness) * .20)))
    margin = radius * 2 + 2
    x0, y0 = max(0, int(points[:, 0].min()) - margin), max(0, int(points[:, 1].min()) - margin)
    x1, y1 = min(width, int(points[:, 0].max()) + margin + 1), min(height, int(points[:, 1].max()) + margin + 1)
    kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (radius * 2 + 1, radius * 2 + 1))
    return points, kernel, (x0, y0, x1, y1)


def kept_area(size, keep):
    """Where nothing may be erased: each line of a region in `keep`, widened as
    much as an erased line is, or else the region's box. A line that covers no
    pixel once rasterized (a sliver on the page edge) keeps the box instead."""
    width, height = size
    kept = np.zeros((height, width), bool)
    for region in keep:
        lines = region.get('textLines')
        whole = not lines
        for line in lines or []:
            points, kernel, (x0, y0, x1, y1) = line_window(line['polygon'], width, height)
            shape = np.zeros((max(0, y1 - y0), max(0, x1 - x0)), np.uint8)
            cv2.fillPoly(shape, [points - [x0, y0]], 255)
            if not shape.any():
                whole = True
            kept[y0:y1, x0:x1] |= cv2.dilate(shape, kernel) > 0
        if whole:
            x, y, w, h = region['box']
            kept[
                math.floor(y * height / 1000):math.ceil((y + h) * height / 1000),
                math.floor(x * width / 1000):math.ceil((x + w) * width / 1000),
            ] = True
    return kept


def removal_mask(size, probability, regions, keep=()):
    """The glyph pixels to erase: detected ink near each line of `regions`.
    Nothing of a region in `keep` (text OCR could not read) is erased: its ink
    does not count as a neighbour's ink, and its area is cleared from the
    widened mask."""
    width, height = size
    kept = kept_area(size, keep)
    result = np.zeros((height, width), np.uint8)
    for region in regions:
        for line in region.get('textLines', []):
            points, kernel, (x0, y0, x1, y1) = line_window(line['polygon'], width, height)
            allowed = np.zeros((y1 - y0, x1 - x0), np.uint8)
            cv2.fillPoly(allowed, [points - [x0, y0]], 255)
            allowed = cv2.dilate(allowed, kernel)
            ink = ((probability[y0:y1, x0:x1] >= 48) & (allowed > 0) & ~kept[y0:y1, x0:x1]).astype(np.uint8) * 255
            result[y0:y1, x0:x1] |= cv2.dilate(ink, kernel)
    result[kept] = 0
    return result


def execution(candidate):
    """What /health and every page report about the device."""
    cpu = candidate.backend == 'cpu'
    return {
        'backend': 'onnxruntime' if cpu else 'directml',
        'device': 'cpu' if cpu else 'gpu',
        'adapter': candidate.as_dict(),
        'precision': 'float32',
    }


class GpuLost(RuntimeError):
    """A GPU chosen by hand stopped working; nothing else may take its place."""


def read_model(lock):
    """The pinned graph, as the very bytes that were checked."""
    expected_path = ROOT / '.runtime/restorer' / lock['file']
    pinned.verify_same_path(ROOT, Path(restorer_path()), expected_path)
    return pinned.verify_file(ROOT, expected_path, lock['bytes'], lock['sha256'])


class Restorer:
    def __init__(self, device='auto'):
        if device not in ('auto', 'cpu', 'gpu'):
            raise ValueError('Invalid restoration device.')
        self.pin = json.loads((ROOT / 'reader/restorer-lock.json').read_text(encoding='utf-8'))
        self.revision, self.device = self.pin['revision'], device
        self.lock = threading.Lock()
        self.backend, info = self._open(device)
        self.fallback_reason = info['fallbackReason']
        self.execution = execution(self.backend.candidate)

    def _open(self, device):
        return open_backend(lambda: read_model(self.pin), device, ROOT / '.runtime/restorer/diagnostics')

    def _use_cpu(self):
        """Leaves the GPU for good: what broke it (a driver reset, too little memory)
        would break the next page too. The next start tries the GPU again."""
        if self.backend is not None:
            self.backend.close()
            self.backend = None
        self.backend, _ = self._open('cpu')
        self.execution = execution(self.backend.candidate)

    def health(self):
        return {
            'ready': True,
            'revision': self.revision,
            'requestedDevice': self.device,
            'execution': self.execution,
            'fallbackReason': self.fallback_reason,
        }

    def restore(self, image, probability, regions, keep=()):
        if probability.shape != (image.height, image.width):
            raise ValueError('Restoration mask size differs from the image.')
        rgb = np.asarray(image.convert('RGB'))
        mask = removal_mask(image.size, probability, regions, keep)
        if not mask.any():
            # Text OCR could not read covers every line to erase: nothing is
            # erased, and the engine warns that no patch came back.
            if keep and removal_mask(image.size, probability, regions).any():
                return {
                    'method': self.revision,
                    'patches': [],
                    'maskedPixels': 0,
                    'imagePixels': image.width * image.height,
                    'execution': self.execution,
                }
            raise ValueError('No text pixels available for restoration.')
        # Connected glyph groups are processed with context at native resolution
        # up to 768px; only the masked pixels are composited back.
        merged = cv2.dilate(mask, np.ones((41, 41), np.uint8))
        count, labels, stats, _ = cv2.connectedComponentsWithStats(merged)
        # Pixels of each group, in one pass over the page. The app takes at most
        # MAX_PATCHES patches, so a page that needs more fails before any model run.
        sizes = np.bincount(labels[mask > 0], minlength=count)
        wanted = [index for index in range(1, count) if sizes[index] >= 4]
        if len(wanted) > MAX_PATCHES:
            raise ValueError('Too many separate text areas to restore on one page.')
        with self.lock:
            if self.backend is None:  # An earlier page could not open the CPU.
                self._use_cpu()
            try:
                patches = self._patches(rgb, mask, labels, stats, wanted)
            except BackendUnavailable as error:
                if self.execution['device'] == 'cpu':
                    raise
                log(f'Restoration: the GPU failed ({error}).')
                if self.device == 'gpu':
                    raise GpuLost('restorer-gpu-failed') from error
                self.fallback_reason = 'The GPU failed while it was in use.'
                self._use_cpu()
                # The whole page again, so one device made every patch.
                patches = self._patches(rgb, mask, labels, stats, wanted)
            used = self.execution
        return {
            'method': self.revision,
            'patches': patches,
            'maskedPixels': int((mask > 0).sum()),
            'imagePixels': image.width * image.height,
            'execution': used,
        }

    def _patches(self, rgb, mask, labels, stats, wanted):
        """One transparent PNG per glyph group, holding only the redrawn glyph pixels."""
        page_height, page_width = mask.shape
        patches = []
        for index in wanted:
            x, y, w, h, _ = stats[index]
            margin = 64
            x0, y0 = max(0, x - margin), max(0, y - margin)
            x1, y1 = min(page_width, x + w + margin), min(page_height, y + h + margin)
            crop = rgb[y0:y1, x0:x1]
            glyphs = ((labels[y0:y1, x0:x1] == index) & (mask[y0:y1, x0:x1] > 0)).astype(np.uint8)
            ratio = min(1., MAX_SIDE / max(crop.shape[:2]))
            target = (max(8, round(crop.shape[1] * ratio)), max(8, round(crop.shape[0] * ratio)))
            pixels = cv2.resize(crop, target)
            selected = cv2.resize(
                (mask[y0:y1, x0:x1] > 0).astype(np.uint8),
                target,
                interpolation=cv2.INTER_NEAREST,
            )
            prediction = cv2.resize(self.backend.predict(pixels, selected), (crop.shape[1], crop.shape[0]))
            rgba = np.dstack([prediction, glyphs * 255])
            rgba[glyphs == 0, :3] = 0  # Do not retain hidden background pixels.
            # Trim transparent context so cache/result size follows the mask.
            py, px = np.nonzero(glyphs)
            bx, by, br, bb = int(px.min()), int(py.min()), int(px.max() + 1), int(py.max() + 1)
            rgba = rgba[by:bb, bx:br]
            buffer = io.BytesIO()
            Image.fromarray(rgba).save(buffer, format='PNG')
            patches.append({
                'box': [
                    (x0 + bx) / page_width * 1000,
                    (y0 + by) / page_height * 1000,
                    (br - bx) / page_width * 1000,
                    (bb - by) / page_height * 1000,
                ],
                'image': 'data:image/png;base64,' + base64.b64encode(buffer.getvalue()).decode('ascii'),
            })
        return patches
