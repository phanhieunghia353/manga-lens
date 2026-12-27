"""Local raster-only detector/OCR service. It never fetches web pages or URLs."""
import argparse
import base64
import hashlib
import hmac
import io
import importlib.util
import json
import os
import socket
import sys
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
import time
import warnings
from regions import deduplicate, group_vertical_columns, recognition_boxes, normalized_region, POSTPROCESS_REVISION
from line_crops import validate_text_lines
from asset_paths import references
from ocr_device_selection import GpuLost
import pinned

ROOT = Path(__file__).resolve().parents[1]
os.environ['HF_HOME'] = str(ROOT / '.runtime' / 'model-cache')
os.environ['HF_HUB_DISABLE_TELEMETRY'] = '1'
os.environ['HF_HUB_OFFLINE'] = '1'
os.environ['TOKENIZERS_PARALLELISM'] = 'false'
# Per-launch secret from the Rust supervisor (environment, never the command line).
# Removed from the environment so child processes do not inherit it. Required:
# a worker without it serves nothing (see require_secret).
WORKER_SECRET = os.environ.pop('MANGA_LENS_WORKER_SECRET', '').encode('ascii', 'ignore')


def require_secret():
    """Workers run only under MangaLens.exe, which passes a secret made for this run."""
    if len(WORKER_SECRET) < 32:
        raise SystemExit('Worker chỉ chạy dưới MangaLens.exe (thiếu khóa phiên). Mở Manga Lens để dùng.')


SECRET_HEADER = 'X-Manga-Worker-Secret'
NONCE_HEADER = 'X-Manga-Worker-Nonce'
PROOF_HEADER = 'X-Manga-Worker-Proof'


class WorkerServer(ThreadingHTTPServer):
    """Owns its port alone. HTTPServer's default SO_REUSEADDR lets another program
    bind the same port on Windows and receive requests meant for the worker."""
    allow_reuse_address = False

    daemon_threads = True
    # Keeps memory bounded, no more: the time limit of a request ends idle
    # connections, and a low number here would let a program on this computer
    # shut the app out by holding a few.
    connections = 2048

    def __init__(self, *args, **kwargs):
        self.slots = threading.BoundedSemaphore(self.connections)
        super().__init__(*args, **kwargs)

    def server_bind(self):
        if hasattr(socket, 'SO_EXCLUSIVEADDRUSE'):
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        super().server_bind()

    def process_request(self, request, client_address):
        # A thread per connection, but not without limit: anything on this
        # computer can connect before it is asked for the secret.
        if not self.slots.acquire(blocking=False):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.slots.release()
            raise

    def handle_error(self, request, client_address):
        # A peer that went away is not an error of the worker, and must not fill its log.
        if not isinstance(sys.exc_info()[1], OSError):
            super().handle_error(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.slots.release()


from PIL import Image, UnidentifiedImageError
Image.MAX_IMAGE_PIXELS = 40_000_000
# A hostile image can make Pillow warn once for each of its broken tags: the log is not filled with them.
warnings.filterwarnings('ignore', category=UserWarning, module=r'PIL\.')

# Pillow opens dozens of formats, whatever a file calls itself. Only the declared
# one is tried: the other decoders are never reached by an image from a page.
FORMATS = {'data:image/png;base64': ('PNG',), 'data:image/jpeg;base64': ('JPEG',), 'data:image/webp;base64': ('WEBP',)}


def decode_image(value):
    head, _, payload = value.partition(',') if isinstance(value, str) and len(value) <= 28_000_000 else ('', '', '')
    if head not in FORMATS:
        raise ValueError('Cần dữ liệu ảnh PNG/JPEG/WebP, không nhận URL hoặc HTML.')
    raw = base64.b64decode(payload, validate=True)
    try:
        image = Image.open(io.BytesIO(raw), formats=FORMATS[head])
    except UnidentifiedImageError:
        raise ValueError('Ảnh không đúng định dạng đã khai báo.') from None
    if image.width * image.height > 40_000_000 or max(image.size) > 16384:
        raise ValueError('Ảnh quá lớn.')
    image.load()
    return image.convert('RGB')


def _build_parser():
    parser = argparse.ArgumentParser()
    parser.add_argument('--port', type=int, default=8771)
    parser.add_argument('--component', choices=['ocr'], default='ocr')
    return parser


def parse_component(argv=None) -> str:
    return _build_parser().parse_args(argv).component


class Reader:
    def __init__(self, component='all'):
        from ocr_catalog import selection
        selected = selection(ROOT) if component in ('all', 'ocr') else {'model': 'manga-ocr', 'device': 'auto'}
        self.torch = None
        self.component = component
        self.device = 'cpu'
        if component in ('all', 'detector') or selected['model'] == 'manga-ocr':
            import torch
            self.torch = torch
            torch.set_num_threads(min(4, max(1, (os.cpu_count() or 2) // 2)))
            self.device = 'cuda' if selected['device'] != 'cpu' and torch.cuda.is_available() else 'cpu'
            if component == 'ocr' and selected['device'] == 'gpu' and self.device == 'cpu':
                raise ValueError('Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác.')
        manifest = ROOT / '.runtime' / 'reader' / 'models.json'
        assets = references()
        raw_models = assets['reader'] if assets else json.loads(manifest.read_text(encoding='utf-8'))
        if not isinstance(raw_models, dict):
            raise ValueError('Invalid reader model references.')
        self.models = dict(raw_models)
        ocr_entry = self.models.get('ocr', {})
        if not isinstance(ocr_entry, dict):
            raise ValueError('Invalid OCR model reference.')
        if ocr_entry.get('customWeights') or 'weights' in ocr_entry:
            raise ValueError('Cấu hình checkpoint OCR ngoài thuộc bản cũ. Chọn lại GGUF trong app để dùng danh mục OCR; file nguồn vẫn được giữ.')
        self.processor = self.detector = self.ocr = None
        if component in ('all', 'detector'):
            from transformers import AutoImageProcessor, RTDetrV2ForObjectDetection
            print(f'Loading detector on {self.device}…', flush=True)
            self.processor = AutoImageProcessor.from_pretrained(self.models['detector']['path'], local_files_only=True)
            self.detector = RTDetrV2ForObjectDetection.from_pretrained(
                self.models['detector']['path'], local_files_only=True
            ).to(self.device).eval()
        if component in ('all', 'ocr'):
            if selected['model'] != 'manga-ocr':
                from ocr_runtime import CatalogOCR
                print('Loading catalog OCR: ' + selected['model'], flush=True)
                self.ocr = CatalogOCR(selected)
            else:
                ocr_lock = json.loads((ROOT / 'reader/ocr-lock.json').read_text(encoding='utf-8'))
                snapshot = (
                    ROOT
                    / '.runtime/model-cache'
                    / ('models--' + ocr_lock['repo'].replace('/', '--'))
                    / 'snapshots'
                    / ocr_lock['revision']
                )
                ocr_path = ocr_entry.get('path')
                if not isinstance(ocr_path, str) or not ocr_path:
                    raise ValueError('Thiếu đường dẫn snapshot Manga OCR đã ghim.')
                verified_snapshot = pinned.verify_same_path(ROOT, Path(ocr_path), snapshot)
                expected_files = {entry['name']: entry for entry in ocr_lock['files']}
                pinned.verify_tree(ROOT, snapshot, expected_files)
                self.models['ocr'] = {
                    'repo': ocr_lock['repo'],
                    'revision': ocr_lock['revision'],
                    'path': str(verified_snapshot),
                }
                from manga_ocr import MangaOcr
                print('Loading Japanese Manga OCR…', flush=True)
                self.ocr = MangaOcr(
                    pretrained_model_name_or_path=str(verified_snapshot),
                    force_cpu=self.device == 'cpu',
                )
        self.lock = threading.Lock()

    def ocr_info(self):
        if hasattr(self.ocr, 'health'):
            return self.ocr.health()
        from ocr_catalog import selection
        selected = selection(ROOT)
        identity = hashlib.sha256(
            json.dumps([selected, self.models['ocr'], self.device, 'legacy-ocr-v1'], sort_keys=True).encode()
        ).hexdigest()
        return {
            'model': 'manga-ocr',
            'name': 'Manga OCR',
            'revision': self.models['ocr']['revision'],
            'pipelineFingerprint': identity,
            'requestedDevice': selected['device'],
            'execution': {'backend': 'pytorch', 'device': self.device},
            'fallbackReason': None,
        }

    def detect(self, image):
        w, h = image.size
        views = [(0, 0, image)]
        if w > 1280 or h > 1800:
            step, size = 1024, 1280
            for y in range(0, h, step):
                for x in range(0, w, step):
                    if len(views) >= 33:
                        break
                    views.append((x, y, image.crop((x, y, min(w, x + size), min(h, y + size)))))
                if len(views) >= 33:
                    break
        found, bubbles = [], []
        with self.lock, self.torch.inference_mode():
            for ox, oy, view in views:
                batch = self.processor(images=view, return_tensors='pt').to(self.device)
                output = self.detector(**batch)
                result = self.processor.post_process_object_detection(
                    output,
                    target_sizes=self.torch.tensor([[view.height, view.width]]),
                    threshold=0.35,
                )[0]
                for score, label, box in zip(
                    result['scores'].tolist(), result['labels'].tolist(), result['boxes'].tolist()
                ):
                    if label not in (0, 1, 2):
                        continue
                    x0, y0, x1, y1 = box
                    x0, y0, x1, y1 = max(0, x0 + ox), max(0, y0 + oy), min(w, x1 + ox), min(h, y1 + oy)
                    if x1 - x0 < 3 or y1 - y0 < 3:
                        continue
                    if label == 0:
                        if view is image:
                            bubbles.append({'pixels': [x0, y0, x1, y1], 'score': score})
                        continue  # Bubble geometry is a grouping veto, never OCR content.
                    found.append(
                        {'pixels': [x0, y0, x1, y1], 'score': score, 'kind': 'dialogue' if label == 1 else 'caption'}
                    )
        # Remove contained column/tile fragments before confidence-based NMS.
        # Raw geometry is used so display padding cannot fuse neighboring text.
        kept = group_vertical_columns(deduplicate(found), bubbles)
        # A generic geometric starting point; full panel reading order is not solved.
        kept.sort(key=lambda r: (round(r['pixels'][1] / 50), -r['pixels'][0]))
        regions = [normalized_region(region, index, w, h) for index, region in enumerate(kept[:300])]
        return {'regions': regions}

    def recognize(self, image, regions):
        from ocr_jobs import recognize_regions_with_info
        with self.lock:
            # Result caching belongs to the engine; a fresh job must read pixels again.
            result, info = recognize_regions_with_info(image, regions, self.ocr)
            # The device that read this request, taken before the lock is released:
            # the catalog OCR reports its own batch; Manga OCR runs where it was loaded.
            info = dict(info if info is not None else self.ocr_info())
            info['execution'] = dict(info['execution'])
            result['execution'] = dict(info['execution'])
            result['ocr'] = info
            return result

class Handler(BaseHTTPRequestHandler):
    reader = None
    # Seconds to wait for the next bytes of a request, or for an answer to be
    # taken. It never limits the model: no socket is waited on meanwhile.
    timeout = 15
    deadline = None

    def handle(self):
        # And seconds in all for the request line and headers: a byte now and
        # then must not hold the connection.
        self.deadline = threading.Timer(self.timeout, self.expire)
        self.deadline.daemon = True
        self.deadline.start()
        try:
            super().handle()
        finally:
            self.deadline.cancel()

    def expire(self):
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def parse_request(self):
        parsed = super().parse_request()
        if self.deadline:
            self.deadline.cancel()
        return parsed

    def log_message(self, *_):
        pass  # Do not log image bytes or recognized text.

    def send_json(self, status, data, headers=None):
        raw = json.dumps(data, ensure_ascii=False).encode('utf-8')
        try:
            self.send_response(status)
            self.send_header('Content-Type', 'application/json; charset=utf-8')
            self.send_header('Content-Length', str(len(raw)))
            self.send_header('Cache-Control', 'no-store')
            for name, value in (headers or {}).items():
                self.send_header(name, value)
            self.end_headers()
            self.wfile.write(raw)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, TimeoutError):
            pass

    def local(self):
        host = self.headers.get('Host', '').split(':')[0]
        return host in ('127.0.0.1', 'localhost') and not self.headers.get('Origin')

    def allowed(self):
        if not self.local() or not WORKER_SECRET:
            return False
        given = self.headers.get(SECRET_HEADER, '').encode('ascii', 'ignore')
        return hmac.compare_digest(given, WORKER_SECRET)

    def proof(self):
        # /health needs no secret: the app asks with a fresh nonce and checks this
        # HMAC before it sends the secret or any image, so a program that took the
        # port cannot pass as the worker.
        nonce = self.headers.get(NONCE_HEADER, '')
        if not WORKER_SECRET or not 16 <= len(nonce) <= 128 or not nonce.isascii():
            return {}
        return {PROOF_HEADER: hmac.new(WORKER_SECRET, nonce.encode('ascii'), hashlib.sha256).hexdigest()}

    def do_OPTIONS(self):
        self.send_json(403, {'error': 'Browser pages cannot call this reader directly.'})

    def do_GET(self):
        if not self.local():
            return self.send_json(403, {'error': 'Local module requests only.'})
        if self.path != '/health':
            return self.send_json(404, {'error': 'Not found.'})
        # Read once: a GPU lost meanwhile must not show two devices in one answer.
        ocr = self.reader.ocr_info() if self.reader.component in ('ocr', 'all') else None
        layouts = ['boxes', 'vertical-columns'] + (['text-lines'] if importlib.util.find_spec('cv2') else [])
        return self.send_json(
            200,
            {
                'contractVersion': '1',
                'ready': ocr is None or ocr.get('ready', True),
                'postprocessRevision': POSTPROCESS_REVISION,
                'ocrRevision': 'ink-block-v2',
                'ocrLayouts': layouts,
                'languages': ['ja'],
                'device': self.reader.device,
                'execution': (
                    ocr['execution']
                    if self.reader.component == 'ocr'
                    else {'backend': 'pytorch', 'device': self.reader.device}
                ),
                'ocr': ocr,
                'models': {
                    key: {'repo': data['repo'], 'revision': data['revision']}
                    for key, data in self.reader.models.items()
                },
            },
            self.proof(),
        )

    def do_POST(self):
        if not self.allowed():
            return self.send_json(403, {'error': 'Local module requests only.'})
        if self.path not in ('/detect', '/recognize') or (self.path == '/detect' and self.reader.detector is None):
            return self.send_json(404, {'error': 'Not found.'})
        if not self.headers.get('Content-Type', '').startswith('application/json'):
            return self.send_json(415, {'error': 'JSON required.'})
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if length <= 0 or length > 29_000_000:
                raise ValueError('Payload không hợp lệ hoặc quá lớn.')
            data = json.loads(self.rfile.read(length))
            image = decode_image(data.get('image'))
            if str(data.get('contractVersion')) != '1':
                raise ValueError('Cần Module API v1.')
            if data.get('sourceLanguage') not in ('ja', 'auto'):
                raise ValueError('Bộ OCR mặc định hiện chỉ hỗ trợ tiếng Nhật.')
            start = time.monotonic()
            result = (
                self.reader.detect(image)
                if self.path == '/detect'
                else self.reader.recognize(image, data.get('regions'))
            )
            result['elapsedMs'] = round((time.monotonic() - start) * 1000)
            if self.path == '/detect':
                result['execution'] = {'backend': 'pytorch', 'device': self.reader.device}
            self.send_json(200, result)
        except (ValueError, KeyError, TypeError, Image.DecompressionBombError) as error:
            self.send_json(400, {'error': str(error)})
        except GpuLost as error:
            self.send_json(500, {'error': str(error)})  # A code the app turns into advice.
        except Exception:
            self.send_json(500, {'error': 'Bộ đọc ảnh gặp lỗi. Kiểm tra runtime và mô hình.'})


if __name__ == '__main__':
    args = _build_parser().parse_args()
    component = parse_component(['--component', args.component])
    require_secret()
    Handler.reader = Reader(component)
    print(f'Local detector/OCR ready at http://127.0.0.1:{args.port}', flush=True)
    WorkerServer(('127.0.0.1', args.port), Handler).serve_forever()
