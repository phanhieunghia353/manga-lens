"""One active catalog OCR, owned by the app's worker process. No result cache across requests."""
import hashlib
import json
from pathlib import Path
import threading
from ocr_catalog import ROOT, OcrAssets, selection, digest
from ocr_device_selection import DeviceEngine, DeviceState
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
        output = ROOT / '.runtime/ocr/diagnostics'
        self.engine = DeviceEngine(
            'OCR', self.settings['device'], lambda device: open_ocr(self.assets, device, ort, output)
        )

    def _describe(self, state, fallback_reason=None):
        """The OCR as one backend ran it: a new dict, so a later batch never changes it."""
        return {
            'ready': not self.failure and state.backend is not None,
            'error': self.failure,
            'model': self.assets.model,
            'name': self.assets.source['name'],
            'revision': self.assets.source['revision'],
            'pipelineFingerprint': state.backend.fingerprint if state.backend else None,
            'requestedDevice': self.settings['device'],
            'execution': self.engine.execution(state),
            'fallbackReason': fallback_reason or self.engine.fallback_reason(state),
            'license': self.assets.source['license'],
        }

    def read_many_with_info(self, images):
        """The batch's results and the device that read them, taken under the same lock.
        A batch over the GPU limit under Tự động is read again, whole, on a CPU backend
        opened for it alone; the GPU backend stays the session's backend."""
        with self.lock:
            if self.failure:
                raise RuntimeError(self.failure)
            try:
                results, state = self.engine.run(lambda backend: self._read(backend, images))
                return results, self._describe(state)
            except CapacityExceeded:
                if self.settings['device'] != 'auto':
                    raise ValueError(
                        'Vùng chữ vượt giới hạn OCR trên GPU. Chọn Tự động hoặc CPU để đọc đầy đủ, không cắt chữ.'
                    ) from None
            cpu = DeviceState(*self.engine.open_cpu())
            try:
                # The GPU results are discarded: the caller receives one complete CPU batch.
                return cpu.backend.read_many(images), self._describe(
                    cpu,
                    'Vùng chữ dài vượt giới hạn GPU; đọc lại toàn bộ yêu cầu bằng CPU để giữ đủ chữ.',
                )
            finally:
                cpu.backend.close()

    @staticmethod
    def _read(backend, images):
        """A GPU that broke may read nothing without an error, so a batch without any
        text counts only while the GPU still reads the test picture."""
        from ocr_backend import check_reading
        results = backend.read_many(images)
        if results and backend.candidate.backend != 'cpu' and not any(result['text'] for result in results):
            check_reading(backend)
        return results

    def read_many(self, images):
        return self.read_many_with_info(images)[0]

    def __call__(self, image):
        return self.read_many([image])[0]['text']

    def health(self):
        return self._describe(self.engine.state)

    def close(self):
        self.engine.close()
