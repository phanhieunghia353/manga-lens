"""Hardware routing shared by the OCR, detector and restoration workers. No model imports, downloads or device ordinals persisted."""
from dataclasses import dataclass

MODELS = frozenset({'charspot-small', 'nar-r16', 'ppocrv6-small', 'lama'})


def log(message):
    """A line in the worker's log. A full or broken log must not stop the work."""
    try:
        print(message, flush=True)
    except (OSError, ValueError):
        pass


class BackendUnavailable(RuntimeError):
    """Expected hardware/runtime incompatibility; Auto may try its next candidate."""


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
