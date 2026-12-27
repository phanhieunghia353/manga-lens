"""Tests for ocr_device_selection: log, DeviceState, and DeviceEngine."""
from dataclasses import FrozenInstanceError, fields, is_dataclass
import io
from pathlib import Path
import sys
import threading
from types import SimpleNamespace
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))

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


GPU_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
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
                with self.assertRaises(BackendUnavailable):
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


if __name__ == '__main__':
    unittest.main()
