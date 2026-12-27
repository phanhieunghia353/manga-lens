"""Tests for ocr_device_selection: log, DeviceState, and DeviceEngine."""
from dataclasses import FrozenInstanceError, fields, is_dataclass
import gc
import io
from pathlib import Path
import sys
import threading
from types import SimpleNamespace
import unittest
from unittest import mock
import weakref

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))

import ocr_backend
import ocr_device_selection as ods
from ocr_device_selection import (
    BackendSelectionError,
    BackendUnavailable,
    DeviceCandidate,
    DeviceEngine,
    DeviceState,
    log,
)
from ocr_graph import CapacityExceeded
import ocr_runtime
from ocr_runtime import CatalogOCR
from seeing_fakes import black_square, see


GPU_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
CUDA_CANDIDATE = DeviceCandidate('cuda-native', 0, 'nvidia', 'NVIDIA GPU', 'cuda:0')
CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')


class _BrokenStream:
    def __init__(self, make_exc):
        self._make_exc = make_exc

    def write(self, _text):
        raise self._make_exc()

    def flush(self):
        raise self._make_exc()


def _make_backend(candidate, events=None, tag=None):
    name = tag or candidate.backend

    def close():
        if events is not None:
            events.append(f'close-{name}')

    return SimpleNamespace(candidate=candidate, close=close)


class LogTests(unittest.TestCase):
    def test_log_writes_one_line_to_stderr_and_nothing_to_stdout(self):
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch('sys.stdout', stdout), mock.patch('sys.stderr', stderr):
            log('hello device engine')
        self.assertEqual(stdout.getvalue(), '')
        self.assertEqual(stderr.getvalue(), 'hello device engine\n')

    def test_log_swallows_oserror_and_valueerror(self):
        for exc_factory in (
            lambda: OSError('disk full'),
            lambda: ValueError('closed stream'),
            lambda: UnicodeEncodeError('cp1252', 'x', 0, 1, 'cannot encode'),
        ):
            with self.subTest(exc=type(exc_factory()).__name__):
                with mock.patch('sys.stderr', _BrokenStream(exc_factory)):
                    log('should not raise')


class DeviceStateTests(unittest.TestCase):
    def test_device_state_is_frozen_dataclass_with_expected_fields(self):
        self.assertTrue(is_dataclass(DeviceState))
        self.assertEqual([f.name for f in fields(DeviceState)], ['backend', 'info', 'lost'])
        state = DeviceState(backend='b', info={'k': 1}, lost=False)
        with self.assertRaises(FrozenInstanceError):
            state.lost = True
        with self.assertRaises(FrozenInstanceError):
            state.backend = None
        with self.assertRaises(FrozenInstanceError):
            state.info = None


class DeviceEngineTests(unittest.TestCase):
    def test_init_opens_once_logs_fallbacks_and_chosen_candidate(self):
        events = []
        gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
        info = {
            'fallbacks': [
                {'name': 'Broken CUDA', 'reason': 'driver too old'},
                {'name': 'Other Adapter', 'reason': 'unsupported'},
            ],
            'fallbackReason': None,
        }

        def opener(device):
            events.append(('open', device))
            return gpu, info

        stderr = io.StringIO()
        stdout = io.StringIO()
        with mock.patch('sys.stderr', stderr), mock.patch('sys.stdout', stdout):
            engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')

        self.assertEqual(events, [('open', 'auto')])
        self.assertEqual(engine.state, DeviceState(gpu, info, lost=False))
        self.assertEqual(stdout.getvalue(), '')
        logged = stderr.getvalue()
        self.assertIn('Broken CUDA', logged)
        self.assertIn('driver too old', logged)
        self.assertIn('Other Adapter', logged)
        self.assertIn('unsupported', logged)
        self.assertIn('Intel GPU', logged)

    def test_init_propagates_open_backend_errors(self):
        err = BackendSelectionError([{'reason': 'no gpu'}])
        with self.assertRaises(BackendSelectionError) as ctx:
            DeviceEngine('OCR', 'gpu', lambda _dev: (_ for _ in ()).throw(err))
        self.assertIs(ctx.exception, err)

        with self.assertRaises(ValueError):
            DeviceEngine('OCR', 'auto', lambda _dev: (_ for _ in ()).throw(ValueError('bad')))

    def test_run_returns_result_and_state_that_did_the_work(self):
        gpu = _make_backend(GPU_CANDIDATE)
        info = {'fallbacks': [], 'fallbackReason': None}
        engine = DeviceEngine('OCR', 'auto', lambda _dev: (gpu, info))
        result, state = engine.run(lambda b: f'ran:{b.candidate.backend}')
        self.assertEqual(result, 'ran:directml')
        self.assertEqual(state, DeviceState(gpu, info, lost=False))

    def test_auto_gpu_loss_closes_gpu_before_opening_cpu_and_reuses_cpu(self):
        events = []
        gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
        cpu = _make_backend(CPU_CANDIDATE, events, 'cpu')
        gpu_info = {'fallbacks': [], 'fallbackReason': None}
        cpu_info = {'fallbacks': [], 'fallbackReason': None}

        def opener(device):
            events.append(f'open-{device}')
            if device == 'auto':
                return gpu, gpu_info
            if device == 'cpu':
                return cpu, cpu_info
            raise AssertionError(f'unexpected device {device}')

        engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
        stderr = io.StringIO()

        def work(backend):
            events.append(f'work-{backend.candidate.backend}')
            if backend is gpu:
                raise BackendUnavailable('dml device removed')
            return 'ok-cpu'

        with mock.patch('sys.stderr', stderr):
            result, state = engine.run(work)

        self.assertEqual(result, 'ok-cpu')
        self.assertEqual(state, DeviceState(cpu, cpu_info, lost=True))
        self.assertEqual(engine.state, state)
        self.assertEqual(
            events,
            ['open-auto', 'work-directml', 'close-gpu', 'open-cpu', 'work-cpu'],
        )
        self.assertIn('dml device removed', stderr.getvalue())

        # Subsequent runs use the CPU backend directly without reopening anything.
        result2, state2 = engine.run(work)
        self.assertEqual(result2, 'ok-cpu')
        self.assertEqual(state2, state)
        self.assertEqual(events.count('open-cpu'), 1)
        self.assertEqual(events.count('close-gpu'), 1)

    def test_gpu_or_cpu_preference_or_cpu_backend_propagates_without_closing_or_opening(self):
        for pref, cand in (
            ('gpu', GPU_CANDIDATE),
            ('cpu', CPU_CANDIDATE),
            ('auto', CPU_CANDIDATE),
        ):
            with self.subTest(pref=pref, backend=cand.backend):
                events = []
                backend = _make_backend(cand, events, 'b')
                info = {'fallbacks': [], 'fallbackReason': None}

                def opener(device):
                    events.append(f'open-{device}')
                    return backend, info

                engine = DeviceEngine('OCR', pref, opener)
                initial_state = engine.state
                with self.assertRaises(ods.GpuLost if pref == 'gpu' else BackendUnavailable):
                    engine.run(lambda _b: (_ for _ in ()).throw(BackendUnavailable('lost')))
                self.assertEqual(events, [f'open-{pref}'])
                self.assertEqual(engine.state, initial_state)

    def test_other_work_exceptions_propagate_and_change_nothing(self):
        for exc in (
            ValueError('bad input'),
            CapacityExceeded('too long'),
            RuntimeError('plain runtime error'),
        ):
            with self.subTest(exc=type(exc).__name__):
                events = []
                gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
                info = {'fallbacks': [], 'fallbackReason': None}
                engine = DeviceEngine('OCR', 'auto', lambda d: (events.append(f'open-{d}') or (gpu, info)))
                with self.assertRaises(type(exc)):
                    engine.run(lambda _b: (_ for _ in ()).throw(exc))
                self.assertEqual(events, ['open-auto'])
                self.assertEqual(engine.state, DeviceState(gpu, info, lost=False))

    def test_double_failure_sets_none_state_and_next_run_retries_cpu_only(self):
        for cpu_exc in (
            OSError('disk'),
            ValueError('corrupt'),
            BackendUnavailable('cpu busy'),
            RuntimeError('ort fail'),
        ):
            with self.subTest(cpu_exc=type(cpu_exc).__name__):
                events = []
                gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
                cpu = _make_backend(CPU_CANDIDATE, events, 'cpu')
                gpu_info = {'fallbacks': [], 'fallbackReason': None}
                cpu_info = {'fallbacks': [], 'fallbackReason': None}
                cpu_attempts = [0]

                def opener(device):
                    events.append(f'open-{device}')
                    if device == 'auto':
                        return gpu, gpu_info
                    if device == 'cpu':
                        cpu_attempts[0] += 1
                        if cpu_attempts[0] == 1:
                            raise cpu_exc
                        return cpu, cpu_info
                    raise AssertionError(f'unexpected device {device}')

                engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
                with self.assertRaises(BackendUnavailable):
                    engine.run(lambda _b: (_ for _ in ()).throw(BackendUnavailable('gpu lost')))

                self.assertEqual(engine.state, DeviceState(None, None, True))
                self.assertEqual(events, ['open-auto', 'close-gpu', 'open-cpu'])

                # Next run retries CPU (never GPU) and succeeds.
                result, state = engine.run(lambda b: f'ok:{b.candidate.backend}')
                self.assertEqual(result, 'ok:cpu')
                self.assertEqual(state, DeviceState(cpu, cpu_info, lost=True))
                self.assertEqual(engine.state, state)
                self.assertEqual(events, ['open-auto', 'close-gpu', 'open-cpu', 'open-cpu'])

    def test_cpu_open_failure_after_gpu_loss_logs_reason_to_stderr(self):
        gpu = _make_backend(GPU_CANDIDATE)
        gpu_info = {'fallbacks': [], 'fallbackReason': None}

        def opener(device):
            if device == 'auto':
                return gpu, gpu_info
            if device == 'cpu':
                raise RuntimeError('cpu model missing')
            raise AssertionError(f'unexpected device {device}')

        engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
        stderr = io.StringIO()
        with mock.patch('sys.stderr', stderr):
            with self.assertRaises(BackendUnavailable):
                engine.run(lambda _b: (_ for _ in ()).throw(BackendUnavailable('gpu lost')))

        logged = stderr.getvalue()
        self.assertIn('RuntimeError', logged)
        self.assertIn('cpu model missing', logged)

    def test_broken_stderr_never_prevents_engine_operations(self):
        for exc_factory in (
            lambda: OSError('broken stderr'),
            lambda: ValueError('closed'),
            lambda: UnicodeEncodeError('cp1252', 'x', 0, 1, 'cannot encode'),
        ):
            with self.subTest(exc=type(exc_factory()).__name__):
                gpu = _make_backend(GPU_CANDIDATE)
                cpu = _make_backend(CPU_CANDIDATE)
                gpu_info = {'fallbacks': [{'name': 'X', 'reason': 'fail'}], 'fallbackReason': None}
                cpu_info = {'fallbacks': [], 'fallbackReason': None}

                def opener(device):
                    return (gpu, gpu_info) if device == 'auto' else (cpu, cpu_info)

                with mock.patch('sys.stderr', _BrokenStream(exc_factory)):
                    engine = DeviceEngine('OCR', 'auto', opener)
                    result, state = engine.run(
                        lambda b: (_ for _ in ()).throw(BackendUnavailable('lost')) if b is gpu else 'ok'
                    )
                self.assertEqual(result, 'ok')
                self.assertTrue(state.lost)

    def test_execution_and_fallback_reason_for_all_states(self):
        gpu = _make_backend(GPU_CANDIDATE)
        cpu = _make_backend(CPU_CANDIDATE)
        gpu_info = {'fallbacks': [], 'fallbackReason': None}
        cpu_info = {'fallbacks': [], 'fallbackReason': 'initial cpu fallback'}

        engine = DeviceEngine('Detector', 'auto', lambda d: (gpu, gpu_info) if d == 'auto' else (cpu, cpu_info), cpu_backend='pytorch')
        gpu_state = engine.state
        self.assertEqual(
            engine.execution(),
            {
                'backend': 'directml',
                'device': 'gpu',
                'adapter': GPU_CANDIDATE.as_dict(),
                'precision': 'float32',
                'gpuLost': False,
            },
        )
        self.assertIsNone(engine.fallback_reason())

        # Trigger GPU loss
        _, cpu_state = engine.run(
            lambda b: (_ for _ in ()).throw(BackendUnavailable('lost')) if b is gpu else 'ok'
        )
        self.assertEqual(
            engine.execution(),
            {
                'backend': 'pytorch',
                'device': 'cpu',
                'adapter': CPU_CANDIDATE.as_dict(),
                'precision': 'float32',
                'gpuLost': True,
            },
        )
        reason = engine.fallback_reason()
        self.assertIsInstance(reason, str)
        self.assertTrue(reason)

        # Explicit state still reports the earlier GPU state
        self.assertEqual(engine.execution(gpu_state)['device'], 'gpu')
        self.assertFalse(engine.execution(gpu_state)['gpuLost'])
        self.assertIsNone(engine.fallback_reason(gpu_state))

        # No-backend state
        none_state = DeviceState(None, None, True)
        self.assertEqual(
            engine.execution(none_state),
            {
                'backend': None,
                'device': 'cpu',
                'adapter': None,
                'precision': 'float32',
                'gpuLost': True,
            },
        )
        none_reason = engine.fallback_reason(none_state)
        self.assertIsInstance(none_reason, str)
        self.assertTrue(none_reason)

        # Initial fallbackReason when not lost
        cpu_engine = DeviceEngine('Detector', 'auto', lambda _d: (cpu, cpu_info), cpu_backend='pytorch')
        self.assertEqual(cpu_engine.fallback_reason(), 'initial cpu fallback')
        self.assertFalse(cpu_engine.execution()['gpuLost'])
        self.assertEqual(cpu_engine.execution()['backend'], 'pytorch')

    def test_open_cpu_does_not_change_state_and_wraps_exceptions(self):
        gpu = _make_backend(GPU_CANDIDATE)
        temp_cpu = _make_backend(CPU_CANDIDATE)
        gpu_info = {'fallbacks': [], 'fallbackReason': None}
        temp_info = {'fallbacks': [], 'fallbackReason': None}
        fail_cpu = [False]

        def opener(device):
            if device == 'auto':
                return gpu, gpu_info
            if fail_cpu[0]:
                raise ValueError('cannot open cpu')
            return temp_cpu, temp_info

        engine = DeviceEngine('OCR', 'auto', opener)
        before = engine.state
        got_backend, got_info = engine.open_cpu()
        self.assertIs(got_backend, temp_cpu)
        self.assertIs(got_info, temp_info)
        self.assertEqual(engine.state, before)

        fail_cpu[0] = True
        with self.assertRaises(BackendUnavailable):
            engine.open_cpu()
        self.assertEqual(engine.state, before)

    def test_close_closes_backend_when_present_and_noop_when_none(self):
        events = []
        gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
        engine = DeviceEngine('OCR', 'auto', lambda _d: (gpu, {}))
        engine.close()
        self.assertEqual(events, ['close-gpu'])

        # With state.backend None, close() does not raise
        def fail_cpu(device):
            if device == 'auto':
                return gpu, {}
            raise BackendUnavailable('no cpu')

        engine2 = DeviceEngine('OCR', 'auto', fail_cpu)
        with self.assertRaises(BackendUnavailable):
            engine2.run(lambda _b: (_ for _ in ()).throw(BackendUnavailable('gpu lost')))
        self.assertIsNone(engine2.state.backend)
        engine2.close()

    def test_two_threads_with_lock_around_run_both_see_cpu_with_one_opening(self):
        events = []
        gpu = _make_backend(GPU_CANDIDATE, events, 'gpu')
        cpu = _make_backend(CPU_CANDIDATE, events, 'cpu')
        gpu_info = {'fallbacks': [], 'fallbackReason': None}
        cpu_info = {'fallbacks': [], 'fallbackReason': None}
        open_lock = threading.Lock()

        def opener(device):
            with open_lock:
                events.append(f'open-{device}')
                if device == 'auto':
                    return gpu, gpu_info
                return cpu, cpu_info

        engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
        run_lock = threading.Lock()
        barrier = threading.Barrier(2)
        results = []

        def worker():
            barrier.wait(timeout=5)
            with run_lock:
                res, state = engine.run(
                    lambda b: (_ for _ in ()).throw(BackendUnavailable('gpu lost'))
                    if b is gpu
                    else b.candidate.backend
                )
                results.append((res, state, engine.execution(state)))

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join(timeout=5)
        t2.join(timeout=5)

        self.assertEqual(len(results), 2)
        for res, state, execution in results:
            self.assertEqual(res, 'cpu')
            self.assertTrue(state.lost)
            self.assertEqual(execution['device'], 'cpu')
            self.assertEqual(execution['backend'], 'onnxruntime')
            self.assertTrue(execution['gpuLost'])
        self.assertEqual(events.count('open-cpu'), 1)
        self.assertEqual(events.count('close-gpu'), 1)

    def test_auto_leaves_failing_cuda_gpu_just_like_directml(self):
        def run_gpu_loss(gpu_candidate):
            events = []
            gpu = _make_backend(gpu_candidate, events, 'gpu')
            cpu = _make_backend(CPU_CANDIDATE, events, 'cpu')
            gpu_info = {'fallbacks': [], 'fallbackReason': None}
            cpu_info = {'fallbacks': [], 'fallbackReason': None}

            def opener(device):
                events.append(f'open-{device}')
                if device == 'auto':
                    return gpu, gpu_info
                if device == 'cpu':
                    return cpu, cpu_info
                raise AssertionError(f'unexpected device {device}')

            def work(backend, item):
                events.append(f'work-{backend.candidate.backend}')
                if backend.candidate.backend != 'cpu':
                    raise BackendUnavailable(f'{backend.candidate.backend} lost on {item}')
                return f'{backend.candidate.backend}:{item}'

            stderr = io.StringIO()
            with mock.patch('sys.stderr', stderr):
                engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
                before_exec = engine.execution()
                before_reason = engine.fallback_reason()
                result1, state1 = engine.run(lambda b: work(b, 'page-1'))
                result2, state2 = engine.run(lambda b: work(b, 'page-2'))
            return {
                'before_exec': before_exec,
                'before_reason': before_reason,
                'result1': result1,
                'result2': result2,
                'state1_lost': state1.lost,
                'state2_same': state2 == state1,
                'after_exec': engine.execution(),
                'after_reason': engine.fallback_reason(),
                'events': events,
                'stderr': stderr.getvalue(),
                'backend_is_cpu': engine.state.backend is cpu,
            }

        cuda = run_gpu_loss(CUDA_CANDIDATE)
        dml = run_gpu_loss(GPU_CANDIDATE)

        self.assertEqual(cuda['before_exec']['backend'], 'cuda-native')
        self.assertEqual(cuda['before_exec']['device'], 'gpu')
        self.assertFalse(cuda['before_exec']['gpuLost'])
        self.assertIsNone(cuda['before_reason'])

        self.assertEqual(cuda['result1'], 'cpu:page-1')
        self.assertEqual(cuda['result2'], 'cpu:page-2')
        self.assertTrue(cuda['state1_lost'])
        self.assertTrue(cuda['state2_same'])
        self.assertTrue(cuda['backend_is_cpu'])
        self.assertEqual(
            cuda['events'],
            ['open-auto', 'work-cuda-native', 'close-gpu', 'open-cpu', 'work-cpu', 'work-cpu'],
        )
        self.assertEqual(cuda['after_exec'], dml['after_exec'])
        self.assertEqual(cuda['after_reason'], dml['after_reason'])
        self.assertEqual(cuda['after_reason'], ods.GPU_LOST)
        self.assertIn('cuda-native', cuda['stderr'])

        explicit_events = []
        explicit_cuda = _make_backend(CUDA_CANDIDATE, explicit_events, 'cuda')
        explicit_engine = DeviceEngine(
            'OCR',
            'gpu',
            lambda d: (explicit_events.append(f'open-{d}') or (explicit_cuda, {'fallbacks': [], 'fallbackReason': None})),
        )
        with self.assertRaises(ods.GpuLost):
            explicit_engine.run(lambda _b: (_ for _ in ()).throw(BackendUnavailable('cuda lost')))
        self.assertEqual(explicit_events, ['open-gpu'])
        self.assertIs(explicit_engine.state.backend, explicit_cuda)
        self.assertFalse(explicit_engine.state.lost)

    def test_failed_gpu_backend_and_traceback_session_released_without_gc(self):
        class _FailingSession:
            def run(self, text):
                raise BackendUnavailable(f'gpu failed on {text}')

        class _GpuBackend:
            def __init__(self, candidate):
                self.candidate = candidate
                self.session = _FailingSession()

            def run(self, text):
                session = self.session
                return session.run(text)

            def close(self):
                self.session = None

        class _CpuBackend:
            def __init__(self, candidate, on_run):
                self.candidate = candidate
                self._on_run = on_run

            def run(self, text):
                self._on_run()
                return f'cpu:{text}'

            def close(self):
                pass

        refs = {}
        session_alive_at_cpu_open = []
        alive_during_cpu_work = []

        def opener(device):
            if device == 'auto':
                backend = _GpuBackend(GPU_CANDIDATE)
                refs['backend'] = weakref.ref(backend)
                refs['session'] = weakref.ref(backend.session)
                return backend, {'fallbacks': [], 'fallbackReason': None}
            if device == 'cpu':
                session_alive_at_cpu_open.append(refs['session']() is not None)
                return _CpuBackend(
                    CPU_CANDIDATE,
                    lambda: alive_during_cpu_work.append(
                        (refs['backend']() is not None, refs['session']() is not None)
                    ),
                ), {'fallbacks': [], 'fallbackReason': None}
            raise AssertionError(f'unexpected device {device}')

        was_gc_enabled = gc.isenabled()
        gc.disable()
        try:
            with mock.patch('sys.stderr', io.StringIO()):
                engine = DeviceEngine('OCR', 'auto', opener, cpu_backend='onnxruntime')
                self.assertIsNotNone(refs['backend']())
                self.assertIsNotNone(refs['session']())

                result, state = engine.run(lambda b: b.run('page-1'))

            self.assertEqual(result, 'cpu:page-1')
            self.assertTrue(state.lost)
            self.assertEqual(engine.execution()['device'], 'cpu')
            self.assertEqual(session_alive_at_cpu_open, [False])
            self.assertEqual(alive_during_cpu_work, [(False, False)])
            self.assertIsNone(refs['backend']())
            self.assertIsNone(refs['session']())
        finally:
            if was_gc_enabled:
                gc.enable()

    def test_cuda_preflight_failure_using_directml_reports_gpu_directml_not_lost(self):
        events = []
        dml_adapter = {
            'index': 0,
            'vendor': 'intel',
            'name': 'Intel GPU',
            'software': False,
            'luid': '00000000:00000000',
            'dedicatedVideoBytes': 4 << 30,
        }
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'NVIDIA GPU', 'uuid': 'cuda-0'}
        hardware = {
            'adapters': [dml_adapter],
            'cudaDevices': [cuda_device],
            'providers': ['DmlExecutionProvider', 'CPUExecutionProvider'],
            'notes': [],
        }

        class _FailingCudaBackend:
            def __init__(self, assets, candidate):
                self.assets = assets
                self.candidate = candidate
                self.closed = False
                events.append(('open', candidate.backend))

            def preflight(self):
                events.append(('preflight', self.candidate.backend))
                raise BackendUnavailable('cuda preflight failed')

            def close(self):
                self.closed = True
                events.append(('close', self.candidate.backend))

        class _WorkingDirectMLBackend:
            def __init__(self, assets, candidate, ort, output, *, threads=8, cache_size=4):
                self.assets = assets
                self.candidate = candidate
                self.closed = False
                self.fingerprint = 'dml-fp'
                events.append(('open', candidate.backend))

            def preflight(self):
                events.append(('preflight', self.candidate.backend))

            def read_many(self, images):
                return [{'text': see(image.convert('RGB'))} for image in images]

            def close(self):
                self.closed = True
                events.append(('close', self.candidate.backend))

        fake_ort = SimpleNamespace(
            __file__=str(ocr_runtime.ROOT / '.runtime/reader-venv/Lib/site-packages/_fake_ort_init.py'),
            __version__='1.24.4',
            get_available_providers=lambda: list(hardware['providers']),
        )
        fake_assets = SimpleNamespace(
            model='nar-r16',
            source={'name': 'NAR R16', 'revision': 'r1', 'license': 'NonCommercial'},
        )
        settings = {'schemaVersion': 1, 'model': 'nar-r16', 'device': 'auto'}

        with (
            mock.patch.dict(sys.modules, {'onnxruntime': fake_ort}),
            mock.patch.object(ocr_runtime, 'OcrAssets', lambda _model: fake_assets),
            mock.patch.object(ocr_backend, 'discover_hardware', lambda _ort: hardware),
            mock.patch.object(ocr_backend, 'NativeCudaOCR', _FailingCudaBackend),
            mock.patch.object(ocr_backend, 'OnnxOCR', _WorkingDirectMLBackend),
            mock.patch('sys.stderr', io.StringIO()),
        ):
            worker = CatalogOCR(settings)
            health = worker.health()
            self.assertTrue(health['ready'])
            self.assertEqual(health['execution']['device'], 'gpu')
            self.assertEqual(health['execution']['backend'], 'directml')
            self.assertFalse(health['execution']['gpuLost'])
            self.assertIsNone(health['fallbackReason'])
            self.assertEqual(worker.engine.state.info['execution']['device'], 'gpu')
            self.assertEqual(worker.engine.state.info['execution']['backend'], 'directml')

            results, info = worker.read_many_with_info([black_square()])
            self.assertEqual(results, [{'text': 'あ'}])
            self.assertEqual(info['execution']['device'], 'gpu')
            self.assertEqual(info['execution']['backend'], 'directml')
            self.assertFalse(info['execution']['gpuLost'])
            self.assertIsNone(info['fallbackReason'])

            worker.close()

        self.assertEqual(
            events,
            [
                ('open', 'cuda-native'),
                ('preflight', 'cuda-native'),
                ('close', 'cuda-native'),
                ('open', 'directml'),
                ('preflight', 'directml'),
                ('close', 'directml'),
            ],
        )

    def test_gpu_lost_on_explicit_gpu_and_error_types_for_all_devices(self):
        """explicit 'gpu' turns BackendUnavailable into GpuLost('gpu-failed') and retries the same GPU;
        auto-without-cpu and 'cpu' raise BackendUnavailable; CapacityExceeded passes through for all devices."""
        self.assertTrue(hasattr(ods, 'GpuLost'), 'GpuLost must be defined in ocr_device_selection')
        GpuLost = ods.GpuLost
        self.assertTrue(issubclass(GpuLost, RuntimeError))
        self.assertFalse(issubclass(GpuLost, BackendUnavailable))

        class _InputBackend:
            def __init__(self, candidate, events):
                self.candidate = candidate
                self._events = events
                self.seen = []
                self.closed = False

            def run(self, item):
                self.seen.append(item)
                if item == 'gpu-broken':
                    raise BackendUnavailable(f'{self.candidate.backend} lost on {item}')
                if item == 'oversized':
                    raise CapacityExceeded(f'{self.candidate.backend} capacity exceeded')
                return f'{self.candidate.backend}:{item}'

            def close(self):
                self.closed = True
                self._events.append(f'close-{self.candidate.backend}')

        # 1) device='gpu': BackendUnavailable -> GpuLost('gpu-failed'), logs reason, nothing else opened, retries same GPU
        for candidate in (GPU_CANDIDATE, CUDA_CANDIDATE):
            with self.subTest(case='explicit_gpu', backend=candidate.backend):
                events = []
                gpu = _InputBackend(candidate, events)
                info = {'fallbacks': [], 'fallbackReason': None}

                def opener(device, b=gpu, ev=events, i=info):
                    ev.append(f'open-{device}')
                    return b, i

                engine = DeviceEngine('OCR', 'gpu', opener)
                stderr = io.StringIO()
                with mock.patch('sys.stderr', stderr):
                    with self.assertRaises(GpuLost) as ctx:
                        engine.run(lambda b: b.run('gpu-broken'))
                self.assertIs(type(ctx.exception), GpuLost)
                self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                self.assertEqual(str(ctx.exception), 'gpu-failed')
                self.assertIn(f'{candidate.backend} lost on gpu-broken', stderr.getvalue())
                self.assertEqual(events, ['open-gpu'])
                self.assertFalse(gpu.closed)
                self.assertIs(engine.state.backend, gpu)
                self.assertFalse(engine.state.lost)

                # Next call tries the same GPU again
                result, state = engine.run(lambda b: b.run('ok-page'))
                self.assertEqual(result, f'{candidate.backend}:ok-page')
                self.assertIs(state.backend, gpu)
                self.assertFalse(state.lost)
                self.assertEqual(events, ['open-gpu'])
                self.assertEqual(gpu.seen, ['gpu-broken', 'ok-page'])

                # A later failure still tries the same GPU and raises GpuLost('gpu-failed')
                with mock.patch('sys.stderr', io.StringIO()):
                    with self.assertRaises(GpuLost) as ctx2:
                        engine.run(lambda b: b.run('gpu-broken'))
                self.assertEqual(str(ctx2.exception), 'gpu-failed')
                self.assertEqual(events, ['open-gpu'])
                self.assertEqual(gpu.seen, ['gpu-broken', 'ok-page', 'gpu-broken'])

        # 2) device='auto' whose CPU cannot be opened -> BackendUnavailable, not GpuLost
        with self.subTest(case='auto_cpu_open_fails'):
            events = []
            gpu = _InputBackend(GPU_CANDIDATE, events)

            def opener(device):
                events.append(f'open-{device}')
                if device == 'auto':
                    return gpu, {'fallbacks': [], 'fallbackReason': None}
                raise RuntimeError('cpu cannot open')

            engine = DeviceEngine('OCR', 'auto', opener)
            with mock.patch('sys.stderr', io.StringIO()), self.assertRaises(BackendUnavailable) as ctx:
                engine.run(lambda b: b.run('gpu-broken'))
            self.assertNotIsInstance(ctx.exception, GpuLost)
            self.assertTrue(gpu.closed)
            self.assertEqual(events, ['open-auto', 'close-directml', 'open-cpu'])
            self.assertEqual(engine.state, DeviceState(None, None, True))

        # 3) device='cpu' that fails -> BackendUnavailable, not GpuLost
        with self.subTest(case='cpu_fails'):
            events = []
            cpu = _InputBackend(CPU_CANDIDATE, events)
            engine = DeviceEngine(
                'OCR',
                'cpu',
                lambda d: (events.append(f'open-{d}') or (cpu, {'fallbacks': [], 'fallbackReason': None})),
            )
            with mock.patch('sys.stderr', io.StringIO()), self.assertRaises(BackendUnavailable) as ctx:
                engine.run(lambda b: b.run('gpu-broken'))
            self.assertNotIsInstance(ctx.exception, GpuLost)
            self.assertFalse(cpu.closed)
            self.assertEqual(events, ['open-cpu'])
            self.assertIs(engine.state.backend, cpu)
            self.assertFalse(engine.state.lost)

        # 4) CapacityExceeded passes through unchanged for every device
        for pref, candidate in (('auto', GPU_CANDIDATE), ('gpu', GPU_CANDIDATE), ('cpu', CPU_CANDIDATE)):
            with self.subTest(case='capacity_exceeded', pref=pref):
                events = []
                backend = _InputBackend(candidate, events)
                engine = DeviceEngine(
                    'OCR',
                    pref,
                    lambda d, b=backend, ev=events: (
                        ev.append(f'open-{d}') or (b, {'fallbacks': [], 'fallbackReason': None})
                    ),
                )
                with self.assertRaises(CapacityExceeded) as ctx:
                    engine.run(lambda b: b.run('oversized'))
                self.assertIs(type(ctx.exception), CapacityExceeded)
                self.assertNotIsInstance(ctx.exception, GpuLost)
                self.assertNotIsInstance(ctx.exception, BackendUnavailable)
                self.assertEqual(events, [f'open-{pref}'])
                self.assertFalse(backend.closed)
                self.assertIs(engine.state.backend, backend)
                self.assertFalse(engine.state.lost)

                res, state = engine.run(lambda b: b.run('ok-page'))
                self.assertEqual(res, f'{candidate.backend}:ok-page')
                self.assertIs(state.backend, backend)


if __name__ == '__main__':
    unittest.main()
