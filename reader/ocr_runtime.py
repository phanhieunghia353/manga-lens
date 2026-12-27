"""One active catalog OCR, owned by the app's worker process. No result cache across requests."""
import hashlib
import json
from pathlib import Path
import threading
from ocr_catalog import ROOT, OcrAssets, selection, digest
from ocr_device_selection import BackendUnavailable, log
from ocr_graph import CapacityExceeded


class CatalogOCR:
    def __init__(self, settings=None):
        from ocr_backend import open_ocr
        import onnxruntime as ort
        self.settings = settings or selection()
        self.lock = threading.RLock()
        self.failure = None
        library = ROOT / '.runtime/reader-venv/Lib/site-packages'
        if not Path(ort.__file__).resolve().is_relative_to(library.resolve()):
            raise ValueError('OCR phải dùng thư viện đi kèm portable.')
        self.assets = OcrAssets(self.settings['model'])
        if ort.__version__ != '1.24.4':
            raise ValueError('Sai phiên bản bộ chạy OCR đi kèm.')
        self.output = ROOT / '.runtime/ocr/diagnostics'
        self.backend, self.info = open_ocr(self.assets, self.settings['device'], ort, self.output)
        self.open_ocr, self.ort = open_ocr, ort

    def _describe(self, backend, info, fallback_reason=None):
        """The OCR as one backend ran it: a new dict, so a later batch never changes it."""
        return {
            'ready': not self.failure,
            'error': self.failure,
            'model': self.assets.model,
            'name': self.assets.source['name'],
            'revision': self.assets.source['revision'],
            'pipelineFingerprint': backend.fingerprint,
            'requestedDevice': self.settings['device'],
            'execution': dict(info['execution']),
            'fallbackReason': fallback_reason or info.get('fallbackReason'),
            'license': self.assets.source['license'],
        }

    def read_many_with_info(self, images):
        """The batch's results and the device that read them, taken under the same lock.
        A batch over the GPU limit under Tự động is read again, whole, on a CPU backend
        opened for it alone; the GPU backend stays the session's backend. When the GPU
        itself fails under Tự động, the CPU takes its place until the next start."""
        with self.lock:
            if self.failure:
                raise RuntimeError(self.failure)
            try:
                return self.backend.read_many(images), self._describe(self.backend, self.info)
            except CapacityExceeded:
                if self.settings['device'] != 'auto' or self.backend.candidate.backend == 'cpu':
                    raise ValueError(
                        'Vùng chữ vượt giới hạn OCR trên GPU. Chọn Tự động hoặc CPU để đọc đầy đủ, không cắt chữ.'
                    ) from None
            except BackendUnavailable as error:
                if self.settings['device'] != 'auto' or self.backend.candidate.backend == 'cpu':
                    raise
                log(f'OCR: the GPU failed ({error}).')
                cpu, cpu_info = self._open_cpu()
                gpu, self.backend = self.backend, cpu
                self.info = {**cpu_info, 'fallbackReason': 'GPU ngừng hoạt động; đọc chữ bằng CPU tới lần mở app sau.'}
                gpu.close()
                return self.backend.read_many(images), self._describe(self.backend, self.info)
            cpu, cpu_info = self._open_cpu()
            try:
                # The GPU results are discarded: the caller receives one complete CPU batch.
                return cpu.read_many(images), self._describe(
                    cpu,
                    cpu_info,
                    'Vùng chữ dài vượt giới hạn GPU; đọc lại toàn bộ yêu cầu bằng CPU để giữ đủ chữ.',
                )
            finally:
                cpu.close()

    def _open_cpu(self):
        try:
            return self.open_ocr(self.assets, 'cpu', self.ort, self.output / 'capacity-cpu')
        except Exception:
            raise RuntimeError(
                'Không nạp được CPU dự phòng cho yêu cầu này. Thử lại hoặc chọn CPU cho OCR trong app.'
            ) from None

    def read_many(self, images):
        return self.read_many_with_info(images)[0]

    def __call__(self, image):
        return self.read_many([image])[0]['text']

    def health(self):
        return self._describe(self.backend, self.info)

    def close(self):
        self.backend.close()
