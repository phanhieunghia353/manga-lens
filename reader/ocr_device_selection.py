"""Hardware routing shared by the OCR, detector and restoration workers. No model imports, downloads or device ordinals persisted."""
from dataclasses import dataclass
import sys

MODELS = frozenset({'charspot-small', 'nar-r16', 'ppocrv6-small', 'lama'})


def log(message):
    """A line in the worker's log, which the app fills from stderr. A full or
    broken log must not stop the work."""
    try:
        print(message, file=sys.stderr, flush=True)
    except (OSError, ValueError):
        pass


# The app turns this code into advice in its own language (crates/core/src/pipeline.rs).
GPU_FAILED = 'gpu-failed'
GPU_LOST = 'GPU ngừng hoạt động; dùng CPU tới lần mở app sau.'


class BackendUnavailable(RuntimeError):
    """Expected hardware/runtime incompatibility; Auto may try its next candidate."""


class GpuLost(RuntimeError):
    """A GPU chosen by hand stopped working; nothing else may take its place."""


class BackendSelectionError(BackendUnavailable):
    def __init__(self, attempts):
        self.attempts = attempts
        super().__init__('Không dùng được thiết bị đã chọn: ' + '; '.join(a['reason'] for a in attempts))


@dataclass(frozen=True)
class DeviceCandidate:
    backend: str
    device_index: int
    vendor: str
    name: str
    identity: str

    def as_dict(self):
        return {'backend': self.backend, 'deviceIndex': self.device_index,
                'vendor': self.vendor, 'name': self.name, 'identity': self.identity}


def device_candidates(model, preference, adapters, cuda_devices, providers):
    """CUDA ordinals and DXGI indices are different namespaces, including on hybrid laptops."""
    if model not in MODELS or preference not in ('auto', 'cpu', 'gpu'):
        raise ValueError('Model hoặc lựa chọn thiết bị không hợp lệ.')
    cpu = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
    if preference == 'cpu':
        return [cpu]
    candidates = []
    for device in cuda_devices:
        index = device['index']
        if not isinstance(index, int) or isinstance(index, bool) or index < 0:
            raise ValueError('Invalid CUDA ordinal')
        if device.get('vendor') != 'nvidia':
            continue
        candidates.append(DeviceCandidate('cuda-native', index, 'nvidia', device['name'],
                                           'cuda:' + str(device.get('uuid') or f'{index}:{device["name"]}')))
    if 'DmlExecutionProvider' in providers:
        # Prefer discrete memory on multi-adapter machines. This is compatibility routing,
        # not an assertion that a GPU beats CPU or a particular model is fastest there.
        eligible = [a for a in adapters if not a['software'] and a['vendor'] in ('intel', 'amd','nvidia')]
        # NVIDIA can still use the common Windows path when its native CUDA runtime
        # is unavailable; the result reports DirectML, never pretends it is CUDA.
        for adapter in sorted(eligible, key=lambda a: (-a['dedicatedVideoBytes'], a['index'])):
            index = adapter['index']
            if not isinstance(index, int) or isinstance(index, bool) or index < 0:
                raise ValueError('Invalid DXGI adapter index')
            candidates.append(DeviceCandidate('directml', index, adapter['vendor'], adapter['name'],
                                               'dxgi:' + adapter['luid']))
    if preference == 'auto':
        candidates.append(cpu)
    if len({(c.backend, c.device_index) for c in candidates}) != len(candidates):
        raise ValueError('Duplicate hardware candidates')
    return candidates


def select_backend(model, preference, adapters, cuda_devices, providers, factory):
    """Only retain a backend after inference preflight. Unexpected/programming/integrity errors propagate."""
    candidates = device_candidates(model, preference, adapters, cuda_devices, providers)
    attempts = []
    for candidate in candidates:
        backend = None
        try:
            backend = factory(candidate)
            backend.preflight()
        except BaseException as error:
            if backend is not None:
                backend.close()
            if not isinstance(error, BackendUnavailable):
                raise
            attempts.append({**candidate.as_dict(), 'reason': str(error)})
            continue
        result = {'model': model, 'requestedDevice': preference, 'selected': candidate.as_dict(),
                  'fallbacks': attempts, 'fallbackToCPU': candidate.backend == 'cpu' and preference == 'auto',
                  'fallbackReason': ('GPU không khả dụng trong worker hoặc thử suy luận thất bại; dùng CPU.'
                                     if candidate.backend == 'cpu' and preference == 'auto' else None),
                  'selectionPolicy': 'native-cuda-then-shared-directml-v2',
                  'limits': 'Compatibility selection, not a benchmark or certification of untested hardware'}
        return backend, result
    if not attempts:
        attempts = [{'reason': 'Không tìm thấy GPU cùng runtime tương thích cho model đang chọn.'}]
    raise BackendSelectionError(attempts)


@dataclass(frozen=True)
class DeviceState:
    """What a worker runs on. Replaced as one value, so a reader never mixes two devices."""
    backend: object  # None: the GPU failed in use and the CPU could not be opened yet.
    info: dict
    lost: bool = False  # The GPU failed in use; the next start tries it again.


class DeviceEngine:
    """The model of one worker on its device. Under `auto` a GPU that fails in use gives
    way to the CPU until the next start; a GPU chosen by hand never does. The caller
    holds the worker's lock around `run`."""
    def __init__(self, name, device, open_backend, cpu_backend='cpu'):
        self.name, self.device, self.open_backend, self.cpu_backend = name, device, open_backend, cpu_backend
        self.state = DeviceState(*open_backend(device))
        for passed_over in self.state.info.get('fallbacks', ()):
            log(f"{name}: {passed_over.get('name', '?')} is not used: {passed_over['reason']}")
        candidate = self.state.backend.candidate
        log(f'{name}: runs on {candidate.name} ({candidate.backend}).')

    def run(self, work):
        """`work(backend)`, and the state that did it."""
        if self.state.backend is None:
            self._use_cpu()
        try:
            return work(self.state.backend), self.state
        except BackendUnavailable as error:
            log(f'{self.name}: {self.state.backend.candidate.backend} failed: {error}')
            if self.device == 'gpu':
                raise GpuLost(GPU_FAILED) from error
            if self.state.backend.candidate.backend == 'cpu':
                raise
        # Outside `except`: the traceback would keep the GPU session and its memory.
        self._use_cpu()
        return work(self.state.backend), self.state

    def _use_cpu(self):
        """Leaves the GPU for good: what broke it (a driver reset, too little memory)
        would break the next page too."""
        gpu, self.state = self.state.backend, DeviceState(None, None, lost=True)
        if gpu is not None:
            gpu.close()
        self.state = DeviceState(*self.open_cpu(), lost=True)
        log(f'{self.name}: runs on the CPU until the next start.')

    def open_cpu(self):
        try:
            return self.open_backend('cpu')
        except Exception as error:  # Whatever it is, the request was not at fault.
            log(f'{self.name}: the CPU cannot be used: {type(error).__name__}: {error}')
            raise BackendUnavailable(f'cpu: {type(error).__name__}: {error}') from error

    def execution(self, state=None):
        """What /health and every page report about the device."""
        state = state or self.state
        candidate = state.backend.candidate if state.backend else None
        cpu = candidate is None or candidate.backend == 'cpu'
        return {
            'backend': None if candidate is None else self.cpu_backend if cpu else candidate.backend,
            'device': 'cpu' if cpu else 'gpu',
            'adapter': candidate.as_dict() if candidate else None,
            'precision': 'float32',
            'gpuLost': state.lost,
        }

    def fallback_reason(self, state=None):
        state = state or self.state
        return GPU_LOST if state.lost else state.info.get('fallbackReason')

    def close(self):
        if self.state.backend is not None:
            self.state.backend.close()
