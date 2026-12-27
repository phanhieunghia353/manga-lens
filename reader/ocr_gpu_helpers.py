"""ONNX provider selection and DXGI enumeration for app-owned OCR workers."""
from collections import Counter
import ctypes
import json
import os
from pathlib import Path
import uuid
from ocr_device_selection import BackendUnavailable

PROVIDERS = {
    'cpu': 'CPUExecutionProvider',
    'directml': 'DmlExecutionProvider',
    'cuda': 'CUDAExecutionProvider',
    'openvino': 'OpenVINOExecutionProvider',
}


def dxgi_adapters():
    """Enumerate DXGI adapter indices used by DirectML, not CIM ordering or guessed GPU IDs."""
    if os.name != 'nt':
        return []

    class Description(ctypes.Structure):
        _fields_ = [
            ('description', ctypes.c_wchar * 128),
            ('vendorId', ctypes.c_uint32),
            ('deviceId', ctypes.c_uint32),
            ('subSysId', ctypes.c_uint32),
            ('revision', ctypes.c_uint32),
            ('dedicatedVideoMemory', ctypes.c_size_t),
            ('dedicatedSystemMemory', ctypes.c_size_t),
            ('sharedSystemMemory', ctypes.c_size_t),
            ('luidLow', ctypes.c_uint32),
            ('luidHigh', ctypes.c_int32),
            ('flags', ctypes.c_uint32),
        ]

    def call(ptr, slot, result, *types):
        vtable = ctypes.cast(ptr, ctypes.POINTER(ctypes.POINTER(ctypes.c_void_p))).contents
        return ctypes.WINFUNCTYPE(result, ctypes.c_void_p, *types)(vtable[slot])

    library = ctypes.WinDLL('dxgi.dll')
    create = library.CreateDXGIFactory1
    create.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    create.restype = ctypes.c_int32
    guid = (ctypes.c_ubyte * 16).from_buffer_copy(uuid.UUID('770aae78-f26f-4dba-a829-253c83d1b387').bytes_le)
    factory = ctypes.c_void_p()
    status = create(ctypes.byref(guid), ctypes.byref(factory))
    if status < 0:
        raise OSError('CreateDXGIFactory1 failed: ' + hex(status & 0xffffffff))
    output = []
    try:
        for index in range(32):
            adapter = ctypes.c_void_p()
            status = call(
                factory, 12, ctypes.c_int32, ctypes.c_uint32, ctypes.POINTER(ctypes.c_void_p)
            )(factory, index, ctypes.byref(adapter))
            if status & 0xffffffff == 0x887a0002:
                break
            if status < 0:
                raise OSError('EnumAdapters1 failed: ' + hex(status & 0xffffffff))
            try:
                desc = Description()
                status = call(adapter, 10, ctypes.c_int32, ctypes.POINTER(Description))(adapter, ctypes.byref(desc))
                if status < 0:
                    raise OSError('GetDesc1 failed')
                output.append({
                    'index': index,
                    'name': desc.description,
                    'vendorId': desc.vendorId,
                    'vendor': {0x10de: 'nvidia', 0x1002: 'amd', 0x8086: 'intel'}.get(desc.vendorId, 'other'),
                    'deviceId': desc.deviceId,
                    'luid': f'{desc.luidHigh & 0xffffffff:08x}:{desc.luidLow:08x}',
                    'software': bool(desc.flags & 2),
                    'dedicatedVideoBytes': desc.dedicatedVideoMemory,
                    'sharedSystemBytes': desc.sharedSystemMemory,
                })
            finally:
                call(adapter, 2, ctypes.c_uint32)(adapter)
    finally:
        call(factory, 2, ctypes.c_uint32)(factory)
    return output


def create_session(
    ort, model, backend, profile_prefix, *, device_id=0, threads=4, allow_cpu_nodes=True, shape_overrides=None,
    plan_memory_reuse=True,
):
    """Explicit provider only. Unsupported provider/session must fail, never pretend CPU is GPU."""
    if backend not in PROVIDERS:
        raise ValueError('Unknown backend')
    provider = PROVIDERS[backend]
    if provider not in ort.get_available_providers():
        raise ValueError('Requested provider is unavailable: ' + provider)
    if threads < 1 or device_id < 0:
        raise ValueError('Invalid threads/device_id')
    options = ort.SessionOptions()
    options.intra_op_num_threads = threads
    options.inter_op_num_threads = 1
    options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
    # DirectML requires sequential execution and memory patterns disabled.
    options.enable_mem_pattern = backend != 'directml'
    options.enable_mem_reuse = plan_memory_reuse
    for name, value in (shape_overrides or {}).items():
        if not isinstance(name, str) or not isinstance(value, int) or isinstance(value, bool) or value < 1:
            raise ValueError('Invalid graph shape specialization')
        options.add_free_dimension_override_by_name(name, value)
    options.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    options.enable_profiling = profile_prefix is not None
    if profile_prefix is not None:
        options.profile_file_prefix = str(profile_prefix)
    if backend != 'cpu' and not allow_cpu_nodes:
        options.add_session_config_entry('session.disable_cpu_ep_fallback', '1')
    provider_options = {'device_id': str(device_id)} if backend in ('directml', 'cuda') else {}
    if backend == 'openvino':
        provider_options = {'device_type': 'GPU'}
    providers = [(provider, provider_options)]
    if backend != 'cpu' and allow_cpu_nodes:
        providers.append('CPUExecutionProvider')
    source = model if isinstance(model, bytes) else str(model)  # Verified bytes, or a path.
    session = ort.InferenceSession(source, sess_options=options, providers=providers)
    if provider not in session.get_providers():
        raise RuntimeError('Session silently substituted the requested provider')
    session.disable_fallback()  # disables runtime error retry; graph partitioning remains observable.
    return session


def profile_evidence(events, requested):
    """Provider-attributed ORT host events, NOT GPU kernel duration or percent of FLOPs."""
    if requested not in set(PROVIDERS.values()):
        raise ValueError('Unknown requested provider')
    counts = Counter()
    names = {}
    unknown = 0
    for event in events:
        if event.get('cat') != 'Node' or not event.get('name', '').endswith('_kernel_time'):
            continue
        args = event.get('args') or {}
        provider = args.get('provider')
        if not provider:
            unknown += 1
            continue
        counts[provider] += 1
        names.setdefault(provider, set()).add(event['name'])
    gpu_count = sum(n for name, n in counts.items() if name != 'CPUExecutionProvider')
    cpu_count = counts.get('CPUExecutionProvider', 0)
    if requested == 'CPUExecutionProvider':
        execution = 'cpu-observed' if cpu_count and not gpu_count and not unknown else 'inconclusive'
    elif counts.get(requested, 0):
        execution = 'mixed-gpu-cpu-observed' if cpu_count else 'gpu-provider-observed'
        if unknown:
            execution += '-with-unattributed-events'
    elif cpu_count:
        execution = 'cpu-only-observed'
    else:
        execution = 'inconclusive'
    return {
        'requestedProvider': requested,
        'execution': execution,
        'kernelEventsByProvider': dict(counts),
        'unattributedKernelEvents': unknown,
        'uniqueNodeEventsByProvider': {name: len(values) for name, values in names.items()},
        'gpuExecutionObserved': bool(counts.get(requested, 0)) and requested != 'CPUExecutionProvider',
        'limits': (
            'ORT provider-attributed host dispatch events; not GPU kernel timing, utilization, FLOPs coverage, or speedup proof'
        ),
    }


def finish_profile(session, backend):
    try:
        path = Path(session.end_profiling())
        events = json.loads(path.read_text(encoding='utf-8'))
    except Exception as error:  # ONNX Runtime's own errors share no base class.
        raise BackendUnavailable(f'{backend}: no profile of the test run: {error}') from error
    return path, profile_evidence(events, PROVIDERS[backend])
