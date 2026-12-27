"""Device-check contracts for PPBackend, OnnxOCR, NativeCudaOCR, and service /health using fakes only."""
from collections import OrderedDict
import contextlib
import http.client
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import types
from types import SimpleNamespace
import unittest
from unittest import mock
import uuid

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'reader'))

import detector_catalog
from detector_catalog import PPBackend
import ocr_backend
from ocr_backend import NativeCudaOCR, OnnxOCR
import ocr_catalog
from ocr_device_selection import BackendUnavailable, DeviceCandidate, DeviceEngine, select_backend
import ocr_gpu_helpers
from ocr_graph import CapacityExceeded, decode_charspot_values
from seeing_fakes import (
    EOS, VOCAB, CharSpotSession, CudaCharSpot, CudaNar, NarPreprocess, NarSession,
    black_square, charspot_preprocess, nar_text, see,
)
if 'service' not in sys.modules:  # read once, by whichever test imports it first
    os.environ['MANGA_LENS_WORKER_SECRET'] = 'test-secret'
import service  # noqa: E402


DML_CANDIDATE = DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
CPU_CANDIDATE = DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
CUDA_CANDIDATE = DeviceCandidate('cuda-native', 0, 'nvidia', 'GPU', 'cuda:0')

_TEST_PAGE = detector_catalog.test_page()
_TEST_PAGE_RGB = np.asarray(_TEST_PAGE.convert('RGB'))
_TEST_PAGE_PIXELS = _TEST_PAGE_RGB.astype(np.float32).transpose(2, 0, 1)[None]


def _is_test_page(image):
    return np.array_equal(np.asarray(image.convert('RGB')), _TEST_PAGE_RGB)


def _pp_backend(output_dir, boxes):
    backend = PPBackend.__new__(PPBackend)
    backend.candidate = DML_CANDIDATE
    backend.output = Path(output_dir)
    backend.model = None
    backend.session = None
    backend.evidence = None
    backend.seen_pages = []

    def fake_polygons(image):
        backend.seen_pages.append(image)
        return {
            'boxes': np.asarray(boxes, dtype=np.float32),
            'scores': np.full(len(boxes), 0.9, dtype=np.float32),
        }

    backend.polygons = fake_polygons
    return backend


def _onnx_ocr(backend_name='directml'):
    backend = OnnxOCR.__new__(OnnxOCR)
    backend.candidate = DML_CANDIDATE if backend_name == 'directml' else CPU_CANDIDATE
    backend.lock = threading.RLock()
    backend.closed = False
    backend.profiling = True
    backend.sessions = OrderedDict()
    backend.builds = []
    backend.profiles = [{'sha256': 'fake-sha', 'evidence': {'execution': 'gpu-provider-observed'}}]
    return backend


class PPBackendPreflightTests(unittest.TestCase):
    def test_directml_refuses_missing_or_misplaced_box_even_with_gpu_profile(self):
        cases = (
            ('no_box', np.zeros((0, 4, 2), dtype=np.float32)),
            ('wrong_box', [[[0, 0], [30, 0], [30, 30], [0, 30]]]),
        )
        for label, boxes in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                backend = _pp_backend(tmp, boxes)
                profile_path = Path(tmp) / 'profile.json'
                with (
                    mock.patch.object(backend, '_open_session', return_value=SimpleNamespace(tag='profiled')),
                    mock.patch.object(
                        ocr_gpu_helpers,
                        'finish_profile',
                        return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                    ),
                ):
                    with self.assertRaises(BackendUnavailable):
                        backend.preflight()
                self.assertTrue(backend.seen_pages)
                self.assertTrue(all(_is_test_page(p) for p in backend.seen_pages))

    def test_directml_accepts_expected_box_and_reopens_without_profiling_after_drop(self):
        right_box = [[[94, 29], [162, 29], [162, 219], [94, 219]]]
        with tempfile.TemporaryDirectory() as tmp:
            backend = _pp_backend(tmp, right_box)
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(tag='profiled')
            runtime_session = SimpleNamespace(tag='runtime')
            open_calls = []
            polygon_sessions = []

            def fake_open(prefix):
                open_calls.append((prefix, backend.session))
                return profiled_session if prefix is not None else runtime_session

            def fake_polygons(image):
                polygon_sessions.append(backend.session)
                boxes = right_box if _is_test_page(image) else []
                return {
                    'boxes': np.asarray(boxes, dtype=np.float32),
                    'scores': np.full(len(boxes), 0.9, dtype=np.float32),
                }

            backend.polygons = fake_polygons

            with (
                mock.patch.object(backend, '_open_session', side_effect=fake_open),
                mock.patch.object(
                    ocr_gpu_helpers,
                    'finish_profile',
                    return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                ),
            ):
                backend.preflight()

            self.assertEqual(len(open_calls), 2)
            self.assertEqual(open_calls[0], (Path(tmp) / 'preflight', None))
            self.assertEqual(open_calls[1], (None, None))
            self.assertEqual(polygon_sessions, [profiled_session, runtime_session])
            self.assertIs(backend.session, runtime_session)
            self.assertEqual(backend.evidence, {'execution': 'gpu-provider-observed'})

    def test_directml_refuses_when_reopened_runtime_session_loses_test_text(self):
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        empty_box = np.zeros((0, 4, 2), dtype=np.float32)
        with tempfile.TemporaryDirectory() as tmp:
            backend = _pp_backend(tmp, right_box)
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(tag='profiled')
            runtime_session = SimpleNamespace(tag='runtime')

            def fake_open(prefix):
                return profiled_session if prefix is not None else runtime_session

            def fake_polygons(image):
                boxes = right_box if (backend.session is profiled_session and _is_test_page(image)) else empty_box
                return {
                    'boxes': boxes,
                    'scores': np.full(len(boxes), 0.9, dtype=np.float32),
                }

            backend.polygons = fake_polygons

            with (
                mock.patch.object(backend, '_open_session', side_effect=fake_open),
                mock.patch.object(
                    ocr_gpu_helpers,
                    'finish_profile',
                    return_value=(profile_path, {'execution': 'gpu-provider-observed'}),
                ),
            ):
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()

    def test_directml_preflight_checks_profiled_and_reopened_sessions_via_run(self):
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        empty_box = np.zeros((0, 4, 2), dtype=np.float32)

        def make_pp(tmp, outputs_by_tag):
            def fake_processor(*, images, return_tensors):
                arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
                return {
                    'pixel_values': SimpleNamespace(numpy=lambda arr=arr: arr),
                    'target_sizes': [(images.height, images.width)],
                }

            def fake_post_process(outputs, target_sizes=None, **kwargs):
                tag = 'profiled' if float(outputs.last_hidden_state[0, 0, 0]) > 0.5 else 'runtime'
                boxes = outputs_by_tag[tag]
                return [{'boxes': boxes, 'scores': np.full(len(boxes), 0.9, dtype=np.float32)}]

            fake_processor.post_process_object_detection = fake_post_process

            backend = PPBackend.__new__(PPBackend)
            backend.candidate = DML_CANDIDATE
            backend.output = Path(tmp)
            backend.model = None
            backend.session = None
            backend.evidence = None
            backend.torch = SimpleNamespace(
                inference_mode=contextlib.nullcontext,
                from_numpy=lambda arr: arr.copy(),
            )
            backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
            backend.processor = fake_processor
            return backend

        with tempfile.TemporaryDirectory() as tmp:
            profile_path = Path(tmp) / 'profile.json'
            calls = {'profiled': 0, 'runtime': 0}

            def run_profiled(_n, inputs):
                self.assertTrue(np.array_equal(inputs['pixel_values'], _TEST_PAGE_PIXELS))
                calls['profiled'] += 1
                return [np.ones((1, 1, 6), dtype=np.float32)]

            def run_runtime(_n, inputs):
                self.assertTrue(np.array_equal(inputs['pixel_values'], _TEST_PAGE_PIXELS))
                calls['runtime'] += 1
                return [np.zeros((1, 1, 6), dtype=np.float32)]

            profiled_session = SimpleNamespace(run=run_profiled)
            runtime_session = SimpleNamespace(run=run_runtime)
            backend = make_pp(tmp, {'profiled': right_box, 'runtime': right_box})
            with (
                mock.patch.object(backend, '_open_session', side_effect=lambda p: profiled_session if p is not None else runtime_session),
                mock.patch.object(ocr_gpu_helpers, 'finish_profile', return_value=(profile_path, {'execution': 'gpu-provider-observed'})),
            ):
                backend.preflight()
            self.assertEqual(calls, {'profiled': 1, 'runtime': 1})
            self.assertIs(backend.session, runtime_session)

        with tempfile.TemporaryDirectory() as tmp:
            profile_path = Path(tmp) / 'profile.json'
            profiled_session = SimpleNamespace(
                run=lambda _n, inputs: [np.ones((1, 1, 6), dtype=np.float32)] if np.array_equal(inputs['pixel_values'], _TEST_PAGE_PIXELS) else [np.zeros((1, 1, 6), dtype=np.float32)]
            )
            runtime_session = SimpleNamespace(run=lambda _n, _i: [np.zeros((1, 1, 6), dtype=np.float32)])
            backend = make_pp(tmp, {'profiled': right_box, 'runtime': empty_box})
            with (
                mock.patch.object(backend, '_open_session', side_effect=lambda p: profiled_session if p is not None else runtime_session),
                mock.patch.object(ocr_gpu_helpers, 'finish_profile', return_value=(profile_path, {'execution': 'gpu-provider-observed'})),
            ):
                with self.assertRaises(BackendUnavailable):
                    backend.preflight()


class PPBackendPolygonsTests(unittest.TestCase):
    def _make_backend(self, candidate, outputs_iter):
        def fake_post_process(outputs, target_sizes=None, **kwargs):
            return [next(outputs_iter)]

        def fake_processor(*, images, return_tensors):
            arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
            return {
                'pixel_values': SimpleNamespace(numpy=lambda arr=arr: arr),
                'target_sizes': [(images.height, images.width)],
            }

        fake_processor.post_process_object_detection = fake_post_process

        backend = PPBackend.__new__(PPBackend)
        backend.candidate = candidate
        backend.torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
        backend.processor = fake_processor
        run_calls = []
        if candidate.backend == 'cpu':
            backend.session = None

            def fake_model(**batch):
                run_calls.append(batch)
                return SimpleNamespace(last_hidden_state=np.zeros((1, 1, 6), dtype=np.float32))

            backend.model = fake_model
        else:
            backend.model = None

            def fake_run(_names, inputs):
                run_calls.append(inputs)
                return [np.zeros((1, 1, 6), dtype=np.float32)]

            backend.session = SimpleNamespace(run=fake_run)
        return backend, run_calls

    def test_directml_clips_borderline_scores_to_unit_interval(self):
        raw = np.array([[[-0.005, 0.0, 0.25, 0.75, 1.0, 1.005]]], dtype=np.float32)
        expected = np.array([[[0.0, 0.0, 0.25, 0.75, 1.0, 1.0]]], dtype=np.float32)
        captured = {}

        def fake_post_process(outputs, target_sizes=None, **kwargs):
            captured['last_hidden_state'] = outputs.last_hidden_state
            captured['target_sizes'] = target_sizes
            return [{
                'boxes': np.array([[[10, 10], [20, 10], [20, 20], [10, 20]]], dtype=np.float32),
                'scores': np.array([0.9], dtype=np.float32),
            }]

        def fake_processor(*, images, return_tensors):
            arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
            return {
                'pixel_values': SimpleNamespace(numpy=lambda arr=arr: arr),
                'target_sizes': [(images.height, images.width)],
            }

        fake_processor.post_process_object_detection = fake_post_process

        backend = PPBackend.__new__(PPBackend)
        backend.candidate = DML_CANDIDATE
        backend.model = None
        backend.torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: arr.copy(),
        )
        backend.assets = SimpleNamespace(entry={'postprocess': {'threshold': 0.5}})
        backend.processor = fake_processor
        backend.session = SimpleNamespace(run=lambda _names, _inputs: [raw])

        backend.polygons(Image.new('RGB', (16, 16), 'white'))

        self.assertIn('last_hidden_state', captured)
        self.assertTrue(np.array_equal(captured['last_hidden_state'], expected))

    def test_directml_empty_result_only_runs_model_once(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        backend, run_calls = self._make_backend(DML_CANDIDATE, iter([empty]))
        result = backend.polygons(Image.new('RGB', (16, 16), 'white'))
        self.assertEqual(len(result['boxes']), 0)
        self.assertEqual(len(run_calls), 1)

    def test_cpu_empty_result_only_runs_model_once(self):
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        backend, run_calls = self._make_backend(CPU_CANDIDATE, iter([empty]))
        result = backend.polygons(Image.new('RGB', (16, 16), 'white'))
        self.assertEqual(len(result['boxes']), 0)
        self.assertEqual(len(run_calls), 1)

    def test_directml_check_passes_when_known_box_found_and_raises_when_missing(self):
        right_box = {
            'boxes': np.array([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32),
            'scores': np.array([0.95], dtype=np.float32),
        }
        empty = {'boxes': np.zeros((0, 4, 2), dtype=np.float32), 'scores': np.zeros((0,), dtype=np.float32)}
        ok_backend, ok_calls = self._make_backend(DML_CANDIDATE, iter([right_box]))
        ok_backend.check()
        self.assertEqual(len(ok_calls), 1)
        self.assertTrue(np.array_equal(ok_calls[0]['pixel_values'], _TEST_PAGE_PIXELS))

        bad_backend, bad_calls = self._make_backend(DML_CANDIDATE, iter([empty]))
        with self.assertRaises(BackendUnavailable):
            bad_backend.check()
        self.assertEqual(len(bad_calls), 1)
        self.assertTrue(np.array_equal(bad_calls[0]['pixel_values'], _TEST_PAGE_PIXELS))


class FinishProfileTests(unittest.TestCase):
    def test_runtime_error_from_end_profiling_becomes_backend_unavailable(self):
        session = SimpleNamespace(end_profiling=mock.MagicMock(side_effect=RuntimeError('profile failed')))
        with self.assertRaises(BackendUnavailable) as ctx:
            ocr_gpu_helpers.finish_profile(session, 'directml')
        self.assertIn('profile failed', str(ctx.exception))

    def test_single_cpu_node_among_many_gpu_nodes_is_not_gpu_provider_observed(self):
        for backend, provider in (('directml', 'DmlExecutionProvider'), ('cuda', 'CUDAExecutionProvider')):
            gpu_events = [
                {'cat': 'Node', 'name': f'Conv_{i}_kernel_time', 'args': {'provider': provider}}
                for i in range(20)
            ]
            one_cpu = [{'cat': 'Node', 'name': 'Cast_20_kernel_time', 'args': {'provider': 'CPUExecutionProvider'}}]
            with self.subTest(backend=backend), tempfile.TemporaryDirectory() as tmp:
                mixed_path = Path(tmp) / 'mixed.json'
                mixed_path.write_text(json.dumps(gpu_events + one_cpu), encoding='utf-8')
                got_path, mixed = ocr_gpu_helpers.finish_profile(
                    SimpleNamespace(end_profiling=lambda p=mixed_path: str(p)), backend
                )
                self.assertEqual(got_path, mixed_path)
                self.assertNotEqual(mixed['execution'], 'gpu-provider-observed')
                self.assertEqual(mixed['execution'], 'mixed-gpu-cpu-observed')
                self.assertEqual(mixed['kernelEventsByProvider'], {provider: 20, 'CPUExecutionProvider': 1})

                pure_path = Path(tmp) / 'pure.json'
                pure_path.write_text(json.dumps(gpu_events), encoding='utf-8')
                got_path, pure = ocr_gpu_helpers.finish_profile(
                    SimpleNamespace(end_profiling=lambda p=pure_path: str(p)), backend
                )
                self.assertEqual(got_path, pure_path)
                self.assertEqual(pure['execution'], 'gpu-provider-observed')
                self.assertEqual(pure['kernelEventsByProvider'], {provider: 20})


class _CharSpotCore:
    @staticmethod
    def result(order, ids, boxes, scores, factors, vocab):
        sx, sy = factors
        chars = []
        for idx in order:
            x0, y0, x1, y1 = boxes[idx]
            chars.append({
                'char': vocab[int(ids[idx])],
                'box': [float(x0) * sx, float(y0) * sy, float(x1) * sx, float(y1) * sy],
                'score': float(scores[idx]),
            })
        return {'text': ''.join(c['char'] for c in chars), 'chars': chars}


def _charspot_values(
    *,
    characters=4,
    ids=None,
    order=None,
    boxes=None,
    scores=None,
    count=2,
    overflow=False,
    candidate_count=None,
):
    ids_arr = np.zeros(characters, dtype=np.int64) if ids is None else np.asarray(ids, dtype=np.int64)
    order_arr = np.arange(characters, dtype=np.int64) if order is None else np.asarray(order, dtype=np.int64)
    if boxes is None:
        boxes_arr = np.array(
            [[i * 10, i * 10 + 1, i * 10 + 5, i * 10 + 6] for i in range(characters)],
            dtype=np.float32,
        )
    else:
        boxes_arr = np.asarray(boxes, dtype=np.float32)
    scores_arr = np.full(characters, 0.9, dtype=np.float32) if scores is None else np.asarray(scores, dtype=np.float32)
    cand_count = count if candidate_count is None else candidate_count
    return (
        ids_arr,
        order_arr,
        boxes_arr,
        scores_arr,
        np.array(count, dtype=np.int64),
        np.array(overflow, dtype=np.bool_),
        np.array(cand_count, dtype=np.int64),
    )


class DecodeCharSpotValuesTests(unittest.TestCase):
    def test_capacity_exceeded_for_candidates_characters_or_overflow_flag(self):
        vocab = ('A', 'B', 'C', 'D')
        at_limit = decode_charspot_values(
            _charspot_values(characters=4, ids=[0, 1, 2, 3], count=4, overflow=False, candidate_count=6),
            (1.0, 1.0),
            vocab,
            _CharSpotCore,
            candidates=6,
            characters=4,
        )
        self.assertEqual(at_limit['text'], 'ABCD')

        cases = (
            ('candidates_over', dict(count=2, candidate_count=7, overflow=False)),
            ('characters_over', dict(count=5, candidate_count=5, overflow=False)),
            ('flag_alone', dict(count=2, candidate_count=2, overflow=True)),
        )
        for label, params in cases:
            with self.subTest(case=label), self.assertRaises(CapacityExceeded) as ctx:
                decode_charspot_values(
                    _charspot_values(characters=4, ids=[0, 1, 2, 3], **params),
                    (1.0, 1.0),
                    vocab,
                    _CharSpotCore,
                    candidates=6,
                    characters=4,
                )
            self.assertIs(type(ctx.exception), CapacityExceeded)

    def test_reading_order_returns_characters_boxes_and_scores_in_graph_order(self):
        vocab = ('A', 'B', 'C', 'D')
        boxes = [[10, 11, 12, 13], [20, 21, 22, 23], [30, 31, 32, 33], [90, 91, 92, 93]]
        scores = [0.7, 0.8, 0.9, 0.1]
        values = _charspot_values(
            characters=4,
            ids=[0, 1, 2, 3],
            order=[2, 0, 1, 3],
            boxes=boxes,
            scores=scores,
            count=3,
            candidate_count=3,
        )
        result = decode_charspot_values(values, (1.0, 1.0), vocab, _CharSpotCore, candidates=6, characters=4)
        self.assertEqual(result['text'], 'CAB')
        self.assertEqual([c['char'] for c in result['chars']], ['C', 'A', 'B'])
        self.assertEqual(
            [c['box'] for c in result['chars']],
            [[30.0, 31.0, 32.0, 33.0], [10.0, 11.0, 12.0, 13.0], [20.0, 21.0, 22.0, 23.0]],
        )
        for got, want in zip((c['score'] for c in result['chars']), (0.9, 0.7, 0.8)):
            self.assertAlmostEqual(got, want, places=6)

    def test_refuses_order_at_or_past_count_repeated_or_negative(self):
        vocab = ('A', 'B', 'C', 'D')
        ok = decode_charspot_values(
            _charspot_values(characters=4, ids=[0, 1, 2, 3], order=[1, 0, 3, 2], count=2, candidate_count=2),
            (1.0, 1.0),
            vocab,
            _CharSpotCore,
            candidates=6,
            characters=4,
        )
        self.assertEqual(ok['text'], 'BA')

        bad_orders = (
            ('at_count', [0, 2, 0, 0]),
            ('past_count', [0, 3, 0, 0]),
            ('repeated_zero', [0, 0, 0, 0]),
            ('repeated_one', [1, 1, 0, 0]),
            ('negative_first', [-1, 0, 0, 0]),
            ('negative_second', [0, -1, 0, 0]),
        )
        for label, bad_order in bad_orders:
            with self.subTest(case=label), self.assertRaises(ValueError) as ctx:
                decode_charspot_values(
                    _charspot_values(characters=4, ids=[0, 1, 2, 3], order=bad_order, count=2, candidate_count=2),
                    (1.0, 1.0),
                    vocab,
                    _CharSpotCore,
                    candidates=6,
                    characters=4,
                )
            self.assertNotIsInstance(ctx.exception, CapacityExceeded)

    def test_refuses_nan_or_inf_in_any_score_or_box_corner(self):
        vocab = ('A', 'B', 'C')
        base_boxes = np.array([[1, 2, 3, 4], [5, 6, 7, 8], [9, 10, 11, 12]], dtype=np.float32)
        base_scores = np.array([0.8, 0.85, 0.9], dtype=np.float32)
        ok = decode_charspot_values(
            _charspot_values(characters=3, ids=[0, 1, 2], boxes=base_boxes, scores=base_scores, count=3),
            (1.0, 1.0),
            vocab,
            _CharSpotCore,
            candidates=6,
            characters=3,
        )
        self.assertEqual(ok['text'], 'ABC')

        for bad in (float('nan'), float('inf'), float('-inf')):
            for idx in range(3):
                with self.subTest(field='scores', idx=idx, bad=bad), self.assertRaises(ValueError) as ctx:
                    scores = base_scores.copy()
                    scores[idx] = bad
                    decode_charspot_values(
                        _charspot_values(characters=3, ids=[0, 1, 2], boxes=base_boxes, scores=scores, count=3),
                        (1.0, 1.0),
                        vocab,
                        _CharSpotCore,
                        candidates=6,
                        characters=3,
                    )
                self.assertNotIsInstance(ctx.exception, CapacityExceeded)

            for row in range(3):
                for col in range(4):
                    with self.subTest(field='boxes', row=row, col=col, bad=bad), self.assertRaises(ValueError) as ctx:
                        boxes = base_boxes.copy()
                        boxes[row, col] = bad
                        decode_charspot_values(
                            _charspot_values(characters=3, ids=[0, 1, 2], boxes=boxes, scores=base_scores, count=3),
                            (1.0, 1.0),
                            vocab,
                            _CharSpotCore,
                            candidates=6,
                            characters=3,
                        )
                    self.assertNotIsInstance(ctx.exception, CapacityExceeded)

    def test_refuses_more_characters_than_candidates_within_capacities(self):
        vocab = ('A', 'B', 'C', 'D')
        valid = decode_charspot_values(
            _charspot_values(characters=4, ids=[0, 1, 2, 3], count=2, candidate_count=2),
            (1.0, 1.0),
            vocab,
            _CharSpotCore,
            candidates=6,
            characters=4,
        )
        self.assertEqual(valid['text'], 'AB')

        for count, candidate_count in ((2, 1), (1, 0)):
            with self.subTest(count=count, candidate_count=candidate_count):
                with self.assertRaises(ValueError) as ctx:
                    decode_charspot_values(
                        _charspot_values(
                            characters=4,
                            ids=[0, 1, 2, 3],
                            count=count,
                            candidate_count=candidate_count,
                            overflow=False,
                        ),
                        (1.0, 1.0),
                        vocab,
                        _CharSpotCore,
                        candidates=6,
                        characters=4,
                    )
                self.assertNotIsInstance(ctx.exception, CapacityExceeded)


class _FakeSessionOptions:
    def __init__(self):
        self.config_entries = {}
        self.free_dim_overrides = {}

    def add_session_config_entry(self, key, value):
        self.config_entries[key] = value

    def add_free_dimension_override_by_name(self, name, value):
        self.free_dim_overrides[name] = value


class _FakeOrt:
    ExecutionMode = SimpleNamespace(ORT_SEQUENTIAL=0)
    GraphOptimizationLevel = SimpleNamespace(ORT_ENABLE_ALL=99)

    def __init__(self, available_providers):
        self._available = list(available_providers)
        self.opened = []

    def get_available_providers(self):
        return list(self._available)

    def SessionOptions(self):
        return _FakeSessionOptions()

    def InferenceSession(self, source, sess_options=None, providers=None):
        names = [p[0] if isinstance(p, tuple) else p for p in (providers or [])]
        available = [n for n in names if n in self._available]
        session = SimpleNamespace(
            source=source,
            sess_options=sess_options,
            providers=list(providers or []),
            fallback_disabled=False,
            get_providers=lambda: list(available),
        )
        session.disable_fallback = lambda: setattr(session, 'fallback_disabled', True)
        self.opened.append(session)
        return session


class CreateSessionTests(unittest.TestCase):
    def test_directml_and_cuda_pass_requested_device_id(self):
        ort = _FakeOrt(['DmlExecutionProvider', 'CUDAExecutionProvider', 'CPUExecutionProvider'])
        for backend, provider in (('directml', 'DmlExecutionProvider'), ('cuda', 'CUDAExecutionProvider')):
            for device_id in (1, 2):
                with self.subTest(backend=backend, device_id=device_id):
                    session = ocr_gpu_helpers.create_session(ort, b'graph', backend, None, device_id=device_id)
                    self.assertIs(session, ort.opened[-1])
                    self.assertEqual(session.providers[0], (provider, {'device_id': str(device_id)}))
                    self.assertIn(provider, session.get_providers())
                    self.assertTrue(session.fallback_disabled)

    def test_allow_cpu_nodes_false_forbids_cpu_on_every_gpu_backend_but_not_cpu(self):
        ort = _FakeOrt([
            'DmlExecutionProvider',
            'CUDAExecutionProvider',
            'OpenVINOExecutionProvider',
            'CPUExecutionProvider',
        ])
        for backend, provider in (
            ('directml', 'DmlExecutionProvider'),
            ('cuda', 'CUDAExecutionProvider'),
            ('openvino', 'OpenVINOExecutionProvider'),
        ):
            for profile_prefix in (None, 'preflight'):
                with self.subTest(backend=backend, profile_prefix=profile_prefix):
                    session = ocr_gpu_helpers.create_session(
                        ort, b'graph', backend, profile_prefix, allow_cpu_nodes=False
                    )
                    provider_names = [p[0] if isinstance(p, tuple) else p for p in session.providers]
                    self.assertEqual(provider_names, [provider])
                    self.assertNotIn('CPUExecutionProvider', provider_names)
                    self.assertEqual(
                        session.sess_options.config_entries.get('session.disable_cpu_ep_fallback'),
                        '1',
                    )
                    self.assertIs(session.sess_options.enable_profiling, profile_prefix is not None)

        for profile_prefix in (None, 'preflight'):
            with self.subTest(backend='cpu', profile_prefix=profile_prefix):
                session = ocr_gpu_helpers.create_session(
                    ort, b'graph', 'cpu', profile_prefix, allow_cpu_nodes=False
                )
                provider_names = [p[0] if isinstance(p, tuple) else p for p in session.providers]
                self.assertEqual(provider_names, ['CPUExecutionProvider'])
                self.assertNotIn('session.disable_cpu_ep_fallback', session.sess_options.config_entries)

    def test_allow_cpu_nodes_true_lists_gpu_then_cpu_without_disabling_fallback(self):
        ort = _FakeOrt([
            'DmlExecutionProvider',
            'CUDAExecutionProvider',
            'OpenVINOExecutionProvider',
            'CPUExecutionProvider',
        ])
        for backend, provider in (
            ('directml', 'DmlExecutionProvider'),
            ('cuda', 'CUDAExecutionProvider'),
            ('openvino', 'OpenVINOExecutionProvider'),
        ):
            with self.subTest(backend=backend):
                session = ocr_gpu_helpers.create_session(
                    ort, b'graph', backend, None, allow_cpu_nodes=True
                )
                self.assertIs(session, ort.opened[-1])
                provider_names = [p[0] if isinstance(p, tuple) else p for p in session.providers]
                self.assertEqual(provider_names, [provider, 'CPUExecutionProvider'])
                self.assertNotIn('session.disable_cpu_ep_fallback', session.sess_options.config_entries)
                self.assertTrue(session.fallback_disabled)

        cpu_session = ocr_gpu_helpers.create_session(
            ort, b'graph', 'cpu', None, allow_cpu_nodes=True
        )
        self.assertIs(cpu_session, ort.opened[-1])
        cpu_provider_names = [p[0] if isinstance(p, tuple) else p for p in cpu_session.providers]
        self.assertEqual(cpu_provider_names, ['CPUExecutionProvider'])
        self.assertNotIn('session.disable_cpu_ep_fallback', cpu_session.sess_options.config_entries)
        self.assertTrue(cpu_session.fallback_disabled)


class DiscoverHardwareTests(unittest.TestCase):
    def test_nvidia_adapter_with_torch_without_cuda_logs_cuda_to_stderr(self):
        nvidia_adapter = {
            'index': 0,
            'name': 'NVIDIA GeForce',
            'vendorId': 0x10DE,
            'vendor': 'nvidia',
            'deviceId': 1,
            'luid': '0:1',
            'software': False,
            'dedicatedVideoBytes': 8 << 30,
            'sharedSystemBytes': 0,
        }
        fake_torch = SimpleNamespace(
            version=SimpleNamespace(cuda=None, hip=None),
            cuda=SimpleNamespace(is_available=lambda: False),
        )
        ort = SimpleNamespace(get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'])
        stderr = io.StringIO()

        with (
            mock.patch.object(ocr_backend, 'dxgi_adapters', return_value=[nvidia_adapter]),
            mock.patch.dict(sys.modules, {'torch': fake_torch}),
            mock.patch('sys.stderr', stderr),
        ):
            hardware = ocr_backend.discover_hardware(ort)

        self.assertEqual(hardware['cudaDevices'], [])
        self.assertTrue(any('CUDA' in line for line in stderr.getvalue().splitlines()))

    def test_intel_only_adapter_writes_nothing_and_does_not_import_torch(self):
        intel_adapter = {
            'index': 0,
            'name': 'Intel Arc',
            'vendorId': 0x8086,
            'vendor': 'intel',
            'deviceId': 1,
            'luid': '0:2',
            'software': False,
            'dedicatedVideoBytes': 0,
            'sharedSystemBytes': 8 << 30,
        }
        ort = SimpleNamespace(get_available_providers=lambda: ['DmlExecutionProvider', 'CPUExecutionProvider'])
        stderr = io.StringIO()
        real_import = __import__

        def guard_import(name, *args, **kwargs):
            if name == 'torch' or name.startswith('torch.'):
                raise AssertionError('discover_hardware must not import torch for Intel-only adapters')
            return real_import(name, *args, **kwargs)

        with (
            mock.patch.object(ocr_backend, 'dxgi_adapters', return_value=[intel_adapter]),
            mock.patch('builtins.__import__', side_effect=guard_import),
            mock.patch('sys.stderr', stderr),
        ):
            hardware = ocr_backend.discover_hardware(ort)

        self.assertEqual(hardware['cudaDevices'], [])
        self.assertEqual(stderr.getvalue(), '')


class DxgiAdaptersTests(unittest.TestCase):
    def test_dxgi_adapters_maps_pci_vendor_ids(self):
        cards = [
            ('RTX', 0x10DE),
            ('Radeon', 0x1002),
            ('Arc', 0x8086),
            ('Microsoft Basic', 0x1414),
            ('Unknown', 0x0000),
            ('Other', 0x9999),
        ]
        adapters, released, factory_id = self._enumerate_dxgi([(name, vendor_id, 0) for name, vendor_id in cards])

        self.assertEqual(
            [(a['index'], a['name'], a['vendorId'], a['vendor']) for a in adapters],
            [
                (0, 'RTX', 0x10DE, 'nvidia'),
                (1, 'Radeon', 0x1002, 'amd'),
                (2, 'Arc', 0x8086, 'intel'),
                (3, 'Microsoft Basic', 0x1414, 'other'),
                (4, 'Unknown', 0x0000, 'other'),
                (5, 'Other', 0x9999, 'other'),
            ],
        )
        self.assertEqual(released, [*range(1, len(cards) + 1), factory_id])

    def _enumerate_dxgi(self, cards):
        factory_id = 100
        released = []
        expected_guid = uuid.UUID('770aae78-f26f-4dba-a829-253c83d1b387').bytes_le

        def create_factory(guid_ref, out_factory):
            self.assertEqual(bytes(guid_ref._obj), expected_guid)
            out_factory._obj.value = factory_id
            return 0

        def enum_adapters(factory_ptr, index, out_adapter):
            self.assertEqual(factory_ptr.value, factory_id)
            if index >= len(cards):
                return 0x887a0002 - 0x100000000
            out_adapter._obj.value = index + 1
            return 0

        def get_desc(adapter_ptr, out_desc):
            name, vendor_id, flags = cards[adapter_ptr.value - 1]
            desc = out_desc._obj
            desc.description = name
            desc.vendorId = vendor_id
            desc.deviceId = adapter_ptr.value
            desc.luidLow = adapter_ptr.value
            desc.luidHigh = 0
            desc.flags = flags
            return 0

        def release(ptr):
            released.append(ptr.value)
            return 0

        vtables = {factory_id: {12: enum_adapters, 2: release}}
        for index in range(len(cards)):
            vtables[index + 1] = {10: get_desc, 2: release}

        def fake_windll(name):
            self.assertEqual(name, 'dxgi.dll')
            return SimpleNamespace(CreateDXGIFactory1=create_factory)

        with (
            mock.patch.object(ocr_gpu_helpers.os, 'name', 'nt'),
            mock.patch.object(ocr_gpu_helpers.ctypes, 'WinDLL', fake_windll, create=True),
            mock.patch.object(
                ocr_gpu_helpers.ctypes,
                'cast',
                lambda ptr, _typ: SimpleNamespace(contents=vtables[ptr.value]),
            ),
            mock.patch.object(
                ocr_gpu_helpers.ctypes,
                'WINFUNCTYPE',
                lambda *_sig: (lambda fn: fn),
                create=True,
            ),
        ):
            adapters = ocr_gpu_helpers.dxgi_adapters()
        return adapters, released, factory_id

    def test_dxgi_adapters_marks_software_only_when_flag_2_is_set(self):
        cards = [
            ('Hardware', 0x8086, 0),
            ('Remote', 0x8086, 1),
            ('Software', 0x1414, 2),
            ('SoftwareRemote', 0x1414, 3),
        ]
        adapters, released, factory_id = self._enumerate_dxgi(cards)
        self.assertEqual(
            [(a['name'], a['software']) for a in adapters],
            [
                ('Hardware', False),
                ('Remote', False),
                ('Software', True),
                ('SoftwareRemote', True),
            ],
        )
        self.assertEqual(released, [*range(1, len(cards) + 1), factory_id])


class OnnxOCRPreflightTests(unittest.TestCase):
    def test_directml_refuses_wrong_reading_and_capacity_exceeded(self):
        for outcome in ([{'text': '玉'}], CapacityExceeded('overflow')):
            with self.subTest(outcome=outcome):
                backend = _onnx_ocr('directml')
                seen = []

                def fake_read(imgs, outcome=outcome, seen=seen):
                    seen.append(see(imgs[0]))
                    if isinstance(outcome, Exception):
                        raise outcome
                    return outcome

                with (
                    mock.patch.object(backend, 'read_many', side_effect=fake_read),
                    mock.patch.object(backend, '_retire'),
                    mock.patch.object(backend, '_fingerprint', return_value='fp-1'),
                ):
                    with self.assertRaises(BackendUnavailable):
                        backend.preflight()
                self.assertEqual(seen, ['王'])
                self.assertFalse(backend.profiling)

    def test_directml_accepts_expected_reading(self):
        backend = _onnx_ocr('directml')
        fake_reader = CudaCharSpot()
        with (
            mock.patch.object(backend, 'read_many', side_effect=fake_reader.read_many),
            mock.patch.object(backend, '_retire'),
            mock.patch.object(backend, '_fingerprint', return_value='fp-ok') as fp_mock,
        ):
            backend.preflight()
        self.assertEqual(fake_reader.seen, [['王']])
        self.assertFalse(backend.profiling)
        self.assertEqual(backend.fingerprint, 'fp-ok')
        fp_mock.assert_called_once()


class OnnxOCRSessionTests(unittest.TestCase):
    def _backend(self):
        backend = _onnx_ocr('directml')
        backend.profiling = False
        backend.cache_size = 4
        backend.threads = 4
        backend.ort = SimpleNamespace()
        backend.assets = SimpleNamespace(model='nar-r16', graph=Path('model.onnx'), folder=Path('.'))
        return backend

    def test_create_session_value_error_becomes_backend_unavailable(self):
        backend = self._backend()
        with mock.patch.object(ocr_backend, 'create_session', side_effect=ValueError('DmlExecutionProvider missing')):
            with self.assertRaises(BackendUnavailable):
                backend._session(None)
        self.assertEqual(backend.sessions, OrderedDict())

    def test_create_session_success_caches_and_returns_session(self):
        backend = self._backend()
        fake_session = SimpleNamespace(tag='ok')
        with mock.patch.object(ocr_backend, 'create_session', return_value=fake_session):
            got = backend._session(None)
        self.assertIs(got, fake_session)
        self.assertIs(backend.sessions[None], fake_session)

    def test_charspot_sessions_override_each_free_dimension_with_its_own_value(self):
        class _CharSpotOrt(_FakeOrt):
            def InferenceSession(self, source, sess_options=None, providers=None):
                session = super().InferenceSession(source, sess_options=sess_options, providers=providers)
                session.run = CharSpotSession().run
                return session

        ort = _CharSpotOrt(['DmlExecutionProvider', 'CPUExecutionProvider'])
        backend = self._backend()
        backend.ort = ort
        backend.assets = SimpleNamespace(
            model='charspot-small',
            graph=Path('charspot.onnx'),
            folder=Path('.'),
            vocab=VOCAB,
            manifest={'candidateCapacity': 4, 'characterCapacity': 4},
            core=SimpleNamespace(
                preprocess=charspot_preprocess,
                result=lambda selected, ids, boxes, scores, factors, vocab: {
                    'text': ''.join(vocab[int(ids[i])] for i in selected),
                    'chars': [],
                },
            ),
        )

        results = backend.read_many([black_square((256, 128)), black_square((64, 512))])
        self.assertEqual([r['text'] for r in results], ['あ', 'あ'])
        self.assertEqual(len(ort.opened), 2)
        self.assertEqual(ort.opened[0].sess_options.free_dim_overrides, {'height': 256, 'width': 512})
        self.assertEqual(ort.opened[1].sess_options.free_dim_overrides, {'height': 1024, 'width': 128})

        custom = ocr_gpu_helpers.create_session(
            ort, b'graph', 'directml', None, shape_overrides={'batch': 3, 'height': 256, 'width': 512}
        )
        self.assertEqual(
            custom.sess_options.free_dim_overrides,
            {'batch': 3, 'height': 256, 'width': 512},
        )


class NativeCudaPreflightAndErrorTests(unittest.TestCase):
    def _native_charspot(self, read_many_fn):
        backend = NativeCudaOCR.__new__(NativeCudaOCR)
        backend.candidate = CUDA_CANDIDATE
        backend.lock = threading.RLock()
        backend.closed = False
        backend.assets = SimpleNamespace(model='charspot-small')
        backend.api = SimpleNamespace(device='cuda:0', synchronize=lambda device: None)
        backend.obj = SimpleNamespace(read_many=read_many_fn)
        return backend

    def test_preflight_refuses_reading_other_than_expected(self):
        seen = []
        backend = self._native_charspot(
            lambda images: (seen.append(see(images[0])) or [{'text': '玉'}])
        )
        with self.assertRaises(BackendUnavailable):
            backend.preflight()
        self.assertEqual(seen, ['王'])

    def test_charspot_plain_value_error_becomes_backend_unavailable(self):
        backend = self._native_charspot(mock.MagicMock(side_effect=ValueError('bad numbers')))
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(BackendUnavailable):
            backend.read_many([image])


class OnnxOCRCharspotDecodeErrorTests(unittest.TestCase):
    def _charspot_onnx(self, backend_name, *, result_fn=None):
        backend = _onnx_ocr(backend_name)
        backend.assets = SimpleNamespace(
            model='charspot-small',
            vocab=SimpleNamespace(),
            manifest={'candidateCapacity': 64, 'characterCapacity': 32},
            core=SimpleNamespace(
                preprocess=lambda image: (np.zeros((3, 16, 16), dtype=np.float32), (1.0, 1.0)),
                result=result_fn or (lambda *args: {'text': 'ok', 'chars': []}),
            ),
        )
        if backend_name == 'directml':
            prediction = [np.zeros(1, dtype=np.float32)]
        else:
            prediction = (
                np.zeros((1, 4), dtype=np.float32),
                np.zeros((1,), dtype=np.float32),
                np.zeros((1,), dtype=np.int64),
                np.zeros((1,), dtype=np.int64),
            )
        backend._session = lambda shape: SimpleNamespace(run=lambda _names, _inputs: prediction)
        return backend

    def test_directml_capacity_exceeded_stays_capacity_exceeded(self):
        backend = self._charspot_onnx('directml')
        image = Image.new('RGB', (16, 16), 'white')
        with mock.patch.object(ocr_backend, 'decode_charspot_values', side_effect=CapacityExceeded('limit')):
            with self.assertRaises(CapacityExceeded) as ctx:
                backend.read_many([image])
        self.assertIs(type(ctx.exception), CapacityExceeded)

    def test_directml_value_error_becomes_backend_unavailable(self):
        backend = self._charspot_onnx('directml')
        image = Image.new('RGB', (16, 16), 'white')
        with mock.patch.object(ocr_backend, 'decode_charspot_values', side_effect=ValueError('bad gpu values')):
            with self.assertRaises(BackendUnavailable):
                backend.read_many([image])

    def test_cpu_value_error_stays_value_error(self):
        backend = self._charspot_onnx('cpu', result_fn=mock.MagicMock(side_effect=ValueError('bad cpu decode')))
        image = Image.new('RGB', (16, 16), 'white')
        with self.assertRaises(ValueError) as ctx:
            backend.read_many([image])
        self.assertIs(type(ctx.exception), ValueError)


class ServiceHealthTests(unittest.TestCase):
    def _get_health(self, reader):
        class TestHandler(service.Handler):
            pass

        TestHandler.reader = reader
        server = service.WorkerServer(('127.0.0.1', 0), TestHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
            try:
                conn.request('GET', '/health', headers={'Host': f'127.0.0.1:{port}'})
                response = conn.getresponse()
                payload = json.loads(response.read().decode('utf-8'))
                return response.status, payload
            finally:
                conn.close()
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def _reader(self, health_side_effect):
        reader = service.Reader.__new__(service.Reader)
        reader.component = 'ocr'
        reader.device = 'cpu'
        reader.models = {}
        reader.ocr = SimpleNamespace(health=mock.MagicMock(side_effect=health_side_effect))
        return reader

    def test_health_ready_reflects_ocr_health_and_calls_ocr_info_once(self):
        for ready in (False, True):
            with self.subTest(ready=ready):
                snapshot = {
                    'ready': ready,
                    'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False},
                }
                reader = self._reader([snapshot])
                with mock.patch.object(reader, 'ocr_info', wraps=reader.ocr_info) as info_spy:
                    status, body = self._get_health(reader)
                self.assertEqual(status, 200)
                self.assertIs(body['ready'], ready)
                self.assertEqual(body['execution'], snapshot['execution'])
                self.assertEqual(body['ocr'], snapshot)
                info_spy.assert_called_once()

    def test_health_uses_single_snapshot_for_execution_and_ocr(self):
        first = {'ready': True, 'execution': {'backend': 'directml', 'device': 'gpu', 'gpuLost': False}}
        second = {'ready': False, 'execution': {'backend': 'cpu', 'device': 'cpu', 'gpuLost': True}}
        reader = self._reader([first, second])
        with mock.patch.object(reader, 'ocr_info', wraps=reader.ocr_info) as info_spy:
            status, body = self._get_health(reader)
        self.assertEqual(status, 200)
        self.assertIs(body['ready'], True)
        self.assertEqual(body['execution'], first['execution'])
        self.assertEqual(body['ocr'], first)
        info_spy.assert_called_once()


class OwnCodeErrorsAndPropagationTests(unittest.TestCase):
    def _fake_ort_modules(self):
        ort_mod = types.ModuleType('onnxruntime')
        capi_mod = types.ModuleType('onnxruntime.capi')
        state_mod = types.ModuleType('onnxruntime.capi.onnxruntime_pybind11_state')
        for name in ('Fail', 'InvalidArgument', 'InvalidGraph', 'NotImplemented', 'RuntimeException', 'EPFail'):
            setattr(state_mod, name, type(name, (Exception,), {}))
        ort_mod.capi = capi_mod
        capi_mod.onnxruntime_pybind11_state = state_mod
        return {
            'onnxruntime': ort_mod,
            'onnxruntime.capi': capi_mod,
            'onnxruntime.capi.onnxruntime_pybind11_state': state_mod,
        }

    def _make_ort(self, providers, make_session):
        class _Opts(_FakeSessionOptions):
            def __init__(self):
                super().__init__()
                self.enable_profiling = False
                self.profile_file_prefix = None

        class _Ort:
            __version__ = '1.24.4'
            ExecutionMode = SimpleNamespace(ORT_SEQUENTIAL=0)
            GraphOptimizationLevel = SimpleNamespace(ORT_ENABLE_ALL=99)

            def get_available_providers(self):
                return list(providers)

            def SessionOptions(self):
                return _Opts()

            def InferenceSession(self, source, sess_options=None, providers=None):
                names = [p[0] if isinstance(p, tuple) else p for p in (providers or [])]
                primary = names[0]
                inner = make_session(primary, sess_options)

                def end_profiling():
                    path = Path(f'{sess_options.profile_file_prefix}.json')
                    events = [{'cat': 'Node', 'name': 'Conv_0_kernel_time', 'args': {'provider': primary}}]
                    path.write_text(json.dumps(events), encoding='utf-8')
                    return str(path)

                return SimpleNamespace(
                    run=inner.run,
                    get_providers=lambda: [n for n in names if n in providers_set],
                    disable_fallback=lambda: None,
                    end_profiling=end_profiling,
                )

        providers_set = set(providers)
        return _Ort()

    def test_own_code_errors_keyboard_interrupt_and_cuda_capacity_exceeded_propagate(self):
        """preprocess/postprocess bugs, KeyboardInterrupt from session.run, and CUDA CapacityExceeded propagate."""
        modules = self._fake_ort_modules()
        dml_adapter = {
            'index': 0, 'vendor': 'intel', 'name': 'Intel GPU', 'software': False,
            'luid': '00000000:00000000', 'dedicatedVideoBytes': 4 << 30,
        }
        cuda_device = {'index': 0, 'vendor': 'nvidia', 'name': 'RTX', 'uuid': 'cuda-0'}
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']
        right_box = np.asarray([[[94, 29], [162, 29], [162, 219], [94, 219]]], dtype=np.float32)
        other_page = black_square((256, 256))
        square = black_square((32, 64))
        test_pic = ocr_backend.test_picture()

        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(sys.modules, modules), mock.patch('sys.stderr', io.StringIO()):
            folder = Path(tmp)
            for name in ('nar.onnx', 'charspot.onnx', 'model.onnx', 'pp.onnx'):
                (folder / name).write_bytes(name.encode('ascii'))

            # 1) KeyError / TypeError from crop preprocessing (NAR and CharSpot on DirectML)
            for err_cls in (KeyError, TypeError):
                for model in ('nar-r16', 'charspot-small'):
                    with self.subTest(case='preprocess', model=model, error=err_cls.__name__):
                        opened = []
                        if model == 'charspot-small':
                            def buggy_charspot_pre(img, ec=err_cls):
                                if see(img) == 'あ':
                                    raise ec('preprocess bug')
                                return charspot_preprocess(img)

                            assets = SimpleNamespace(
                                model='charspot-small',
                                folder=folder,
                                graph=folder / 'charspot.onnx',
                                source={'revision': 'r1'},
                                runtime_lock_sha='lock-sha',
                                vocab=VOCAB,
                                manifest={'candidateCapacity': 4, 'characterCapacity': 4},
                                core=SimpleNamespace(
                                    preprocess=buggy_charspot_pre,
                                    result=lambda selected, ids, boxes, scores, factors, vocab: {
                                        'text': ''.join(vocab[int(ids[i])] for i in selected),
                                        'chars': [],
                                    },
                                ),
                            )
                            ort = self._make_ort(providers, lambda _p, _o: CharSpotSession())
                        else:
                            class _BuggyNarPreprocess(NarPreprocess):
                                @staticmethod
                                def preprocess(img, target, ec=err_cls):
                                    if see(img) == 'あ':
                                        raise ec('preprocess bug')
                                    return NarPreprocess.preprocess(img, target)

                            assets = SimpleNamespace(
                                model='nar-r16',
                                folder=folder,
                                graph=folder / 'nar.onnx',
                                source={'revision': 'r1'},
                                runtime_lock_sha='lock-sha',
                                vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                                preprocess=_BuggyNarPreprocess,
                            )
                            ort = self._make_ort(providers, lambda _p, _o: NarSession())

                        def factory(cand, a=assets, o=ort, m=model, en=err_cls.__name__, op=opened):
                            op.append(cand.backend)
                            return OnnxOCR(a, cand, o, folder / f'o3-pre-{m}-{en}-{cand.backend}')

                        engine = DeviceEngine(
                            'OCR',
                            'auto',
                            lambda pref, m=model, fac=factory: select_backend(m, pref, [dml_adapter], [], providers, fac),
                            cpu_backend='cpu',
                        )
                        try:
                            gpu_backend = engine.state.backend
                            self.assertEqual(opened, ['directml'])
                            with self.assertRaises(err_cls) as ctx:
                                engine.run(lambda b: b.read_many([square]))
                            self.assertIs(type(ctx.exception), err_cls)
                            self.assertEqual(opened, ['directml'])
                            self.assertIs(engine.state.backend, gpu_backend)
                            self.assertFalse(gpu_backend.closed)
                            self.assertEqual(engine.execution()['device'], 'gpu')
                            self.assertFalse(engine.execution()['gpuLost'])

                            res, state = engine.run(lambda b: b.read_many([test_pic]))
                            self.assertEqual([r['text'] for r in res], ['王'])
                            self.assertIs(state.backend, gpu_backend)
                        finally:
                            engine.close()

            # 2) KeyError / TypeError from PP detector post-processing
            for err_cls in (KeyError, TypeError):
                with self.subTest(case='detector_postprocess', error=err_cls.__name__):
                    opened = []
                    cpu_models = []

                    def fake_processor(*, images, return_tensors):
                        arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
                        return {
                            'pixel_values': SimpleNamespace(numpy=lambda a=arr: a),
                            'target_sizes': [(images.height, images.width)],
                        }

                    def buggy_post_process(outputs, target_sizes=None, ec=err_cls, **kwargs):
                        if float(outputs.last_hidden_state[0, 0, 0]) <= 0.6:
                            raise ec('postprocess bug')
                        return [{'boxes': right_box, 'scores': np.array([0.9], dtype=np.float32)}]

                    fake_processor.post_process_object_detection = buggy_post_process
                    fake_torch = SimpleNamespace(
                        inference_mode=contextlib.nullcontext,
                        from_numpy=lambda arr: arr.copy(),
                    )
                    fake_transformers = SimpleNamespace(
                        AutoImageProcessor=SimpleNamespace(from_pretrained=lambda *_a, **_kw: fake_processor),
                        AutoModelForObjectDetection=SimpleNamespace(
                            from_pretrained=lambda *_a, **_kw: (cpu_models.append('cpu') or SimpleNamespace(eval=lambda: None))
                        ),
                    )
                    pp_assets = SimpleNamespace(
                        folder=folder,
                        graph=folder / 'pp.onnx',
                        entry={'postprocess': {'threshold': 0.5}},
                    )
                    ort = self._make_ort(
                        providers,
                        lambda _p, _o: SimpleNamespace(
                            run=lambda _n, inputs: [
                                np.full(
                                    (1, 1, 6),
                                    0.9 if np.array_equal(inputs['pixel_values'], _TEST_PAGE_PIXELS) else 0.3,
                                    dtype=np.float32,
                                )
                            ]
                        ),
                    )
                    with mock.patch.dict(sys.modules, {'torch': fake_torch, 'transformers': fake_transformers}):
                        def pp_factory(cand, o=ort, en=err_cls.__name__, op=opened):
                            op.append(cand.backend)
                            return PPBackend(pp_assets, cand, o, folder / f'o3-pp-{en}-{cand.backend}')

                        engine = DeviceEngine(
                            'Detector',
                            'auto',
                            lambda pref, fac=pp_factory: select_backend(
                                'ppocrv6-small', pref, [dml_adapter], [], providers, fac
                            ),
                            cpu_backend='pytorch',
                        )
                        try:
                            gpu_backend = engine.state.backend
                            self.assertEqual(opened, ['directml'])
                            with self.assertRaises(err_cls) as ctx:
                                engine.run(lambda b: b.polygons(other_page))
                            self.assertIs(type(ctx.exception), err_cls)
                            self.assertEqual(opened, ['directml'])
                            self.assertEqual(cpu_models, [])
                            self.assertIs(engine.state.backend, gpu_backend)
                            self.assertIsNotNone(gpu_backend.session)
                            self.assertEqual(engine.execution()['device'], 'gpu')
                            self.assertFalse(engine.execution()['gpuLost'])

                            found, state = engine.run(lambda b: b.polygons(_TEST_PAGE))
                            self.assertTrue(np.array_equal(found['boxes'], right_box))
                            self.assertIs(state.backend, gpu_backend)
                        finally:
                            engine.close()

            # 3) KeyboardInterrupt from session.run propagates on NAR, CharSpot, and PP
            class _InterruptNarSession(NarSession):
                def run(self, names, inputs):
                    pictures = [
                        pixels[:used.any(1).sum(), :used.any(0).sum()]
                        for pixels, used in zip(inputs['P'], inputs['V'])
                    ]
                    if any(see(pic) == 'あ' for pic in pictures):
                        raise KeyboardInterrupt('interrupted')
                    return super().run(names, inputs)

            class _InterruptCharSpotSession(CharSpotSession):
                def run(self, names, inputs):
                    padded = inputs['img']
                    rows, columns = np.where(padded[0, 3] == 1)
                    if see(padded[0, :3, :rows.max() + 1, :columns.max() + 1].transpose(1, 2, 0)) == 'あ':
                        raise KeyboardInterrupt('interrupted')
                    return super().run(names, inputs)

            for model in ('nar-r16', 'charspot-small', 'ppocrv6-small'):
                with self.subTest(case='keyboard_interrupt', model=model):
                    opened = []
                    if model == 'ppocrv6-small':
                        def fake_processor(*, images, return_tensors):
                            arr = np.asarray(images.convert('RGB'), dtype=np.float32).transpose(2, 0, 1)[None]
                            return {
                                'pixel_values': SimpleNamespace(numpy=lambda a=arr: a),
                                'target_sizes': [(images.height, images.width)],
                            }

                        fake_processor.post_process_object_detection = lambda outputs, target_sizes=None, **kw: [
                            {'boxes': right_box, 'scores': np.array([0.9], dtype=np.float32)}
                        ]
                        fake_torch = SimpleNamespace(
                            inference_mode=contextlib.nullcontext,
                            from_numpy=lambda arr: arr.copy(),
                        )
                        fake_transformers = SimpleNamespace(
                            AutoImageProcessor=SimpleNamespace(from_pretrained=lambda *_a, **_kw: fake_processor),
                            AutoModelForObjectDetection=SimpleNamespace(from_pretrained=lambda *_a, **_kw: None),
                        )
                        pp_assets = SimpleNamespace(
                            folder=folder,
                            graph=folder / 'pp.onnx',
                            entry={'postprocess': {'threshold': 0.5}},
                        )

                        def pp_run(_n, inputs):
                            if not np.array_equal(inputs['pixel_values'], _TEST_PAGE_PIXELS):
                                raise KeyboardInterrupt('interrupted')
                            return [np.full((1, 1, 6), 0.9, dtype=np.float32)]

                        ort = self._make_ort(providers, lambda _p, _o: SimpleNamespace(run=pp_run))
                        with mock.patch.dict(sys.modules, {'torch': fake_torch, 'transformers': fake_transformers}):
                            engine = DeviceEngine(
                                'Detector',
                                'auto',
                                lambda pref, o=ort, op=opened: select_backend(
                                    'ppocrv6-small',
                                    pref,
                                    [dml_adapter],
                                    [],
                                    providers,
                                    lambda cand: (op.append(cand.backend) or PPBackend(pp_assets, cand, o, folder / f'o3-ki-pp-{cand.backend}')),
                                ),
                                cpu_backend='pytorch',
                            )
                            try:
                                gpu_backend = engine.state.backend
                                with self.assertRaises(KeyboardInterrupt):
                                    engine.run(lambda b: b.polygons(other_page))
                                self.assertEqual(opened, ['directml'])
                                self.assertIs(engine.state.backend, gpu_backend)
                                self.assertIsNotNone(gpu_backend.session)
                                self.assertFalse(engine.execution()['gpuLost'])
                            finally:
                                engine.close()
                    else:
                        if model == 'nar-r16':
                            assets = SimpleNamespace(
                                model='nar-r16',
                                folder=folder,
                                graph=folder / 'nar.onnx',
                                source={'revision': 'r1'},
                                runtime_lock_sha='lock-sha',
                                vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                                preprocess=NarPreprocess,
                            )
                            ort = self._make_ort(providers, lambda _p, _o: _InterruptNarSession())
                        else:
                            assets = SimpleNamespace(
                                model='charspot-small',
                                folder=folder,
                                graph=folder / 'charspot.onnx',
                                source={'revision': 'r1'},
                                runtime_lock_sha='lock-sha',
                                vocab=VOCAB,
                                manifest={'candidateCapacity': 4, 'characterCapacity': 4},
                                core=SimpleNamespace(
                                    preprocess=charspot_preprocess,
                                    result=lambda selected, ids, boxes, scores, factors, vocab: {
                                        'text': ''.join(vocab[int(ids[i])] for i in selected),
                                        'chars': [],
                                    },
                                ),
                            )
                            ort = self._make_ort(providers, lambda _p, _o: _InterruptCharSpotSession())

                        engine = DeviceEngine(
                            'OCR',
                            'auto',
                            lambda pref, m=model, a=assets, o=ort, op=opened: select_backend(
                                m,
                                pref,
                                [dml_adapter],
                                [],
                                providers,
                                lambda cand: (op.append(cand.backend) or OnnxOCR(a, cand, o, folder / f'o3-ki-{m}-{cand.backend}')),
                            ),
                            cpu_backend='cpu',
                        )
                        try:
                            gpu_backend = engine.state.backend
                            with self.assertRaises(KeyboardInterrupt):
                                engine.run(lambda b: b.read_many([square]))
                            self.assertEqual(opened, ['directml'])
                            self.assertIs(engine.state.backend, gpu_backend)
                            self.assertFalse(gpu_backend.closed)
                            self.assertFalse(engine.execution()['gpuLost'])
                        finally:
                            engine.close()

            # 4) CapacityExceeded from native CUDA stays CapacityExceeded
            class _CapCudaCharSpot(CudaCharSpot):
                def __init__(self):
                    super().__init__()
                    net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])
                    self.dense = net
                    self.tail = net

                def read_many(self, images):
                    if any(img.width > 128 for img in images):
                        raise CapacityExceeded('cuda charspot capacity exceeded')
                    return super().read_many(images)

            class _CapCudaNar(CudaNar):
                def __init__(self):
                    super().__init__()
                    self.net = SimpleNamespace(parameters=lambda: [SimpleNamespace(device='cuda:0')])

                def ids(self, arrays):
                    if any(arr.shape[1] > 128 for arr in arrays):
                        raise CapacityExceeded('cuda nar capacity exceeded')
                    return super().ids(arrays)

            fake_torch = SimpleNamespace(inference_mode=contextlib.nullcontext)
            wide = black_square((200, 64))
            normal = black_square((64, 64))
            for model in ('charspot-small', 'nar-r16'):
                with self.subTest(case='cuda_capacity_exceeded', model=model):
                    opened = []
                    assets = SimpleNamespace(
                        model=model,
                        vocab=SimpleNamespace(eos=EOS, decode=nar_text),
                    )

                    def fake_native(a, index):
                        reader = _CapCudaCharSpot() if a.model == 'charspot-small' else _CapCudaNar()
                        api = SimpleNamespace(device=f'cuda:{index}', synchronize=lambda _d: None)
                        return reader, api, {'device': f'cuda:{index}'}

                    with (
                        mock.patch.dict(sys.modules, {'torch': fake_torch}),
                        mock.patch.object(ocr_catalog, 'native_backend', fake_native),
                    ):
                        engine = DeviceEngine(
                            'OCR',
                            'auto',
                            lambda pref, m=model, a=assets, op=opened: select_backend(
                                m,
                                pref,
                                [],
                                [cuda_device],
                                ['CPUExecutionProvider'],
                                lambda cand: (op.append(cand.backend) or NativeCudaOCR(a, cand)),
                            ),
                            cpu_backend='cpu',
                        )
                        try:
                            gpu_backend = engine.state.backend
                            self.assertEqual(opened, ['cuda-native'])
                            with self.assertRaises(CapacityExceeded) as ctx:
                                engine.run(lambda b: b.read_many([wide]))
                            self.assertIs(type(ctx.exception), CapacityExceeded)
                            self.assertEqual(opened, ['cuda-native'])
                            self.assertIs(engine.state.backend, gpu_backend)
                            self.assertFalse(gpu_backend.closed)
                            self.assertIsNotNone(gpu_backend.obj)
                            self.assertEqual(engine.execution()['device'], 'gpu')
                            self.assertFalse(engine.execution()['gpuLost'])

                            res, state = engine.run(lambda b: b.read_many([normal]))
                            self.assertEqual([r['text'] for r in res], ['あ'])
                            self.assertIs(state.backend, gpu_backend)
                        finally:
                            engine.close()


if __name__ == '__main__':
    unittest.main()
