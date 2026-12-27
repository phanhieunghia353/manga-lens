"""App-owned CPU/DirectML/native-CUDA OCR adapters. Assets come only from the bundled catalog."""
from collections import OrderedDict
import hashlib
import importlib
import json
from pathlib import Path
import sys
import threading
import time
from ocr_device_selection import BackendUnavailable, log, select_backend
from ocr_catalog import ROOT, digest, OcrAssets
from ocr_gpu_helpers import create_session, dxgi_adapters, finish_profile
from ocr_graph import CapacityExceeded, decode_charspot_values, bucket_shape, masked_input
from ocr_jobs import readable


def report_cut(count):
    """NAR reads at most 160 characters a line: a longer line comes back cut,
    not failing the page. Only the count is logged, never the text."""
    if count:
        try:
            print(
                f'OCR NAR: {count} line(s) reached the 160-character limit; their text may be cut.',
                file=sys.stderr,
                flush=True,
            )
        except OSError:
            pass  # A full or broken log must not lose the page's readings.


def discover_hardware(ort):
    cuda_devices, notes = [], []
    try:
        adapters = dxgi_adapters()
    except OSError as error:  # No GPU to offer: Tự động uses the CPU, a GPU chosen by hand is refused.
        adapters = []
        notes.append(f'Không liệt kê được GPU: {error}')
        log(f'Cannot list the GPUs: {error}')
    # Avoid importing the much larger Torch runtime for Intel/AMD ONNX workers.
    if any(a['vendor'] == 'nvidia' and not a['software'] for a in adapters):
        try:
            import torch
            if torch.version.cuda and not torch.version.hip and torch.cuda.is_available():
                for index in range(torch.cuda.device_count()):
                    prop = torch.cuda.get_device_properties(index)
                    cuda_devices.append({'index': index, 'vendor': 'nvidia', 'name': prop.name,
                                         'uuid': str(getattr(prop, 'uuid', '') or '')})
            else:
                notes.append('Có NVIDIA nhưng worker chưa có runtime CUDA khả dụng.')
                log('CUDA is not used: this PyTorch has no CUDA.')
        except (ImportError, OSError, RuntimeError) as error:
            notes.append('Không nạp/thăm dò được CUDA trong worker: ' + type(error).__name__ + ': ' + str(error))
            log(f'CUDA is not used: {type(error).__name__}: {error}')
    return {'adapters': adapters, 'cudaDevices': cuda_devices,
            'providers': ort.get_available_providers(), 'notes': notes}


TEST_PICTURE_TEXT = '王'


def test_picture(canvas=None):
    """The character of TEST_PICTURE_TEXT, drawn without a font; for a CharSpot canvas
    (height, width) it stands at the start of a white line of that canvas's proportions."""
    from PIL import Image, ImageDraw
    height, width = canvas or (1, 1)
    short = min(height, width)
    image = Image.new('RGB', (64 * width // short, 64 * height // short), 'white')
    draw = ImageDraw.Draw(image)
    for box in ([11, 11, 52, 16], [17, 29, 46, 34], [11, 47, 52, 52], [29, 11, 34, 52]):
        draw.rectangle(box, fill='black')
    return image


def check_text(backend, result):
    """What the GPU read in `test_picture`."""
    if result['text'] != TEST_PICTURE_TEXT:
        raise BackendUnavailable(f'{backend.candidate.backend}: wrong reading of the test picture.')


def check_reading(backend):
    """For the start of a worker. A GPU that runs without an error may still give wrong
    numbers: it must read a known picture. The CPU is the reference and only has to run."""
    try:
        result = backend.read_many([test_picture()])[0]
    except CapacityExceeded as error:
        raise BackendUnavailable(f'{backend.candidate.backend}: {error}') from error
    if backend.candidate.backend != 'cpu':
        check_text(backend, result)


class OnnxOCR:
    def __init__(self, assets, candidate, ort, output, *, threads=8, cache_size=4):
        if candidate.backend not in ('cpu', 'directml') or not 1 <= cache_size <= 4 or not 1 <= threads <= 14:
            raise ValueError('Invalid shared OCR runtime settings')
        self.assets, self.candidate, self.ort = assets, candidate, ort
        self.output = Path(output)
        self.output.mkdir(parents=True, exist_ok=True)
        self.threads, self.cache_size = threads, cache_size
        self.sessions, self.builds, self.profiles = OrderedDict(), [], []
        self.lock, self.closed = threading.RLock(), False
        self.profiling = True
        state = importlib.import_module('onnxruntime.capi.onnxruntime_pybind11_state')
        self.runtime_errors = tuple(
            getattr(state, name)
            for name in ('Fail', 'InvalidArgument', 'InvalidGraph', 'NotImplemented', 'RuntimeException', 'EPFail')
        )

    def _retire(self, session):
        if self.profiling:
            path, evidence = finish_profile(session, self.candidate.backend)
            try:
                self.profiles.append({'sha256': digest(path), 'evidence': evidence})
            finally:
                path.unlink(missing_ok=True)  # Keep the bounded proof, not accumulating raw profiler logs.

    def _session(self, shape):
        if shape in self.sessions:
            session = self.sessions.pop(shape)
            self.sessions[shape] = session
            return session
        if len(self.sessions) >= self.cache_size:
            _, old = self.sessions.popitem(last=False)
            self._retire(old)
            del old
        assets = self.assets
        model = (
            assets.folder / 'model.onnx'
            if assets.model == 'charspot-small' and self.candidate.backend == 'cpu'
            else assets.graph
        )
        prefix = self.output / f'preflight-{len(self.builds)}' if self.profiling else None
        begin = time.perf_counter()
        try:
            session = create_session(
                self.ort,
                model,
                self.candidate.backend,
                prefix,
                device_id=self.candidate.device_index,
                threads=self.threads,
                allow_cpu_nodes=False,
                shape_overrides={'height': shape[0], 'width': shape[1]} if shape else None,
            )
        except (ValueError, RuntimeError, *self.runtime_errors) as error:  # ValueError: the provider is gone.
            raise BackendUnavailable(f'{self.candidate.backend}: {type(error).__name__}: {error}') from error
        self.builds.append({'shape': shape, 'ms': (time.perf_counter() - begin) * 1000})
        self.sessions[shape] = session
        return session

    def _read_one(self, image, canvas=None):
        """The reading, and the key of the session that gave it."""
        import numpy as np
        assets = self.assets
        image = image.convert('RGB')
        shape, factors = None, None
        if assets.model == 'charspot-small':
            value, factors = assets.core.preprocess(image)
            if self.candidate.backend == 'directml':
                shape = canvas or bucket_shape(*value.shape[-2:])
                inputs = {'img': masked_input(value, canvas=shape)}
            else:
                inputs = {'img': value[None].astype(np.float32)}
        else:
            values = assets.preprocess.empty_inputs(1)
            assets.preprocess.preprocess(
                image,
                {k: v[0] if k in ('P', 'V', 'R', 'C') else v for k, v in values.items()},
            )
            inputs = {
                k: v.astype(np.bool_) if k == 'V' else v.astype(np.int64) if k != 'P' else v
                for k, v in values.items()
            }
        try:
            session = self._session(shape)
            prediction = session.run(None, inputs)
            del session
        except BackendUnavailable:
            raise
        except (RuntimeError, *self.runtime_errors) as error:
            raise BackendUnavailable(f'{self.candidate.backend}: {type(error).__name__}: {error}') from error
        try:
            return self._decode(prediction, factors), shape
        except CapacityExceeded:
            raise
        except ValueError as error:  # The picture was fine; the GPU's numbers are not.
            if self.candidate.backend == 'cpu':
                raise
            raise BackendUnavailable(f'{self.candidate.backend}: {error}') from error

    def _decode(self, prediction, factors):
        import numpy as np
        assets = self.assets
        if assets.model == 'nar-r16':
            ids = prediction[0]
            if ids.shape != (1, 161) or np.any(ids < 0) or np.any(ids > 6817):
                raise ValueError('Invalid NAR result')
            # `cut`: no end of text in the 161 slots, the line was longer than NAR reads.
            return {
                'text': assets.vocab.decode(ids)[0],
                'ids': ids[0].tolist(),
                'cut': not np.any(ids[0] == assets.vocab.eos),
            }
        if self.candidate.backend == 'cpu':
            boxes, scores, ids, order = prediction
            return assets.core.result(order.tolist(), ids, boxes, scores, factors, assets.vocab)
        return decode_charspot_values(
            prediction,
            factors,
            assets.vocab,
            assets.core,
            candidates=assets.manifest['candidateCapacity'],
            characters=assets.manifest['characterCapacity'],
        )

    def read_many(self, images):
        with self.lock:
            if self.closed:
                raise RuntimeError('OCR backend đã đóng.')
            if not isinstance(images, list) or len(images) > 1200:
                raise ValueError('OCR batch phải là danh sách tối đa 1200 crop.')
            # Preserve caller order; no text or image-result cache and no partial result on overflow.
            read = [self._read_one(image) for image in images]
            if self.candidate.backend != 'cpu':
                self._check_silent(read)
            results = [result for result, _ in read]
            if self.assets.model == 'nar-r16':
                report_cut(sum(result['cut'] for result in results))
            return results

    def _check_silent(self, read):
        """A GPU that broke may read nothing without an error, so a session that gave
        this batch no text at all counts only while it still reads the test picture."""
        spoke = {shape for result, shape in read if readable(result['text'])}
        for shape in dict.fromkeys(shape for _, shape in read):
            if shape not in spoke:
                check_text(self, self._read_one(test_picture(shape), shape)[0])

    def preflight(self):
        try:
            check_reading(self)
            while self.sessions:
                self._retire(self.sessions.popitem()[1])
            expected = 'cpu-observed' if self.candidate.backend == 'cpu' else 'gpu-provider-observed'
            if not self.profiles or any(p['evidence']['execution'] != expected for p in self.profiles):
                raise BackendUnavailable('Preflight không chứng minh được backend thực thi đã yêu cầu.')
        finally:
            self.profiling = False
        self.fingerprint = self._fingerprint()

    def _fingerprint(self):
        identity = {
            'model': self.assets.model,
            'revision': self.assets.source['revision'],
            'graph': digest(self.assets.graph),
            'cpuCharspotGraph': (
                digest(self.assets.folder / 'model.onnx') if self.assets.model == 'charspot-small' else None
            ),
            'runtime': self.ort.__version__,
            'device': self.candidate.as_dict(),
            'precision': 'float32',
            'runtimeLock': self.assets.runtime_lock_sha,
            'policy': 'charspot-area512-or-nar-r16-static-v1',
            'threads': self.threads,
            'cacheSize': self.cache_size,
            'adapterCodeSha256': digest(Path(__file__)),
            'selectionCodeSha256': digest(ROOT / 'reader/ocr_device_selection.py'),
        }
        return hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()

    def close(self):
        with self.lock:
            self.closed = True
            while self.sessions:
                try:
                    self._retire(self.sessions.popitem()[1])
                except BackendUnavailable:
                    pass  # A test run that already failed; its reason is on the way.


class NativeCudaOCR:
    def __init__(self, assets, candidate):
        from ocr_catalog import native_backend
        self.assets, self.candidate = assets, candidate
        self.lock, self.closed = threading.RLock(), False
        self.obj, self.api, self.metadata = native_backend(assets, candidate.device_index)

    def read_many(self, images):
        results = self._read_all(images)
        # As the ONNX path: a GPU that broke may read nothing without an error.
        if results and not any(readable(result['text']) for result in results):
            check_text(self, self._read_all([test_picture()])[0])
        return results

    def _read_all(self, images):
        import numpy as np
        import torch
        with self.lock, torch.inference_mode():
            if self.closed:
                raise RuntimeError('OCR backend đã đóng.')
            if not isinstance(images, list) or len(images) > 1200:
                raise ValueError('Invalid OCR batch')
            if not images:
                return []
            charspot = self.assets.model == 'charspot-small'
            crops = images if charspot else [np.array(image.convert('RGB')) for image in images]
            try:
                results = self.obj.read_many(crops) if charspot else self.obj.ids(crops)
                self.api.synchronize(self.api.device)
            except CapacityExceeded:
                raise
            except (RuntimeError, ValueError) as error:  # The GPU was lost, ran out of memory, or gave bad numbers.
                raise BackendUnavailable(f'cuda-native: {type(error).__name__}: {error}') from error
            if not charspot:
                ids = np.asarray(results)
                # As the ONNX path: one row of 161 ids per crop, each a vocabulary id or end of text.
                if (ids.shape != (len(images), 161) or not np.issubdtype(ids.dtype, np.integer)
                        or np.any(ids < 0) or np.any(ids > self.assets.vocab.eos)):
                    raise BackendUnavailable('cuda-native: invalid NAR result')
                results = [
                    {'text': text, 'ids': values.tolist(), 'cut': not np.any(values == self.assets.vocab.eos)}
                    for text, values in zip(self.assets.vocab.decode(ids), ids)
                ]
            if len(results) != len(images):
                raise BackendUnavailable('cuda-native: result count mismatch')
            if self.assets.model == 'nar-r16':
                report_cut(sum(result['cut'] for result in results))
            return results

    def preflight(self):
        try:
            check_reading(self)
        except RuntimeError as error:
            raise BackendUnavailable('CUDA preflight thất bại: ' + str(error)) from error
        nets = [self.obj.dense, self.obj.tail] if self.assets.model == 'charspot-small' else [self.obj.net]
        if {str(p.device) for net in nets for p in net.parameters()} != {self.api.device}:
            raise BackendUnavailable('Native CUDA model device mismatch')
        identity = {
            'model': self.assets.model,
            'native': self.metadata,
            'device': self.candidate.as_dict(),
            'adapterCodeSha256': digest(Path(__file__)),
            'nativeCodeSha256': digest(ROOT / 'reader/ocr_catalog.py'),
        }
        self.fingerprint = hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()

    def close(self):
        with self.lock:
            self.obj = None
            self.closed = True


def open_ocr(assets, preference, ort, output, *, threads=8, hardware=None):
    if hardware is None:
        hardware = (
            {
                'adapters': [],
                'cudaDevices': [],
                'providers': ort.get_available_providers(),
                'notes': ['Chọn CPU: không khởi tạo/thăm dò GPU.'],
            }
            if preference == 'cpu'
            else discover_hardware(ort)
        )

    def factory(candidate):
        if candidate.backend == 'cuda-native':
            try:
                return NativeCudaOCR(assets, candidate)
            except (ImportError, RuntimeError) as error:
                raise BackendUnavailable('CUDA runtime/model unavailable: ' + str(error)) from error
        return OnnxOCR(
            assets,
            candidate,
            ort,
            Path(output) / (candidate.backend + '-' + str(candidate.device_index)),
            threads=threads,
        )

    backend, selection = select_backend(
        assets.model,
        preference,
        hardware['adapters'],
        hardware['cudaDevices'],
        hardware['providers'],
        factory,
    )
    selection['hardware'] = hardware
    selection['pipelineFingerprint'] = backend.fingerprint
    selection['execution'] = {'backend': backend.candidate.backend,
                              'device': 'cpu' if backend.candidate.backend == 'cpu' else 'gpu',
                              'adapter': backend.candidate.as_dict(), 'precision': 'float32'}
    return backend, selection
