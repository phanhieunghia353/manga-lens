"""One bad line does not fail the whole page.

- A degenerate detector line (area under 1 px² or, for PP, not convex) is dropped
  like a zero-size line; malformed detector output still fails the page.
- A region with a line too small to crop is skipped as a whole.
- NAR at its 160-character limit returns the cut text and logs only a count.
"""
import contextlib
import io
import os
import sys
import threading
import types
import unittest
import unittest.mock
from pathlib import Path

import numpy as np
from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'reader'))
import pp_layout
import ocr_jobs
from ctd_layout import build_layout
from detector_catalog import PPDetector
from ocr_backend import NativeCudaOCR, OnnxOCR
from ocr_device_selection import BackendUnavailable, DeviceCandidate
from ocr_jobs import recognize_regions

EOS = 6817


class Vocab:
    """The pinned NAR vocabulary's decode rule: cut at the first end-of-text id."""
    eos = EOS
    chars = [chr(0x4e00+i) for i in range(EOS)]

    def decode(self, rows):
        out = []
        for row in rows:
            row = list(row)
            row = row[:row.index(EOS)] if EOS in row else row
            out.append(''.join(self.chars[i] for i in row if i < EOS))
        return out


def pp_detector(boxes, polygons_fn=None):
    detector = object.__new__(PPDetector)
    detector.layout, detector.lock = pp_layout, threading.Lock()
    backend = types.SimpleNamespace(
        candidate=types.SimpleNamespace(backend='cpu'), polygons=polygons_fn
        or (lambda image: {'boxes': np.asarray(boxes, np.float64), 'scores': np.full(len(boxes), .9)})
    )
    detector.engine = types.SimpleNamespace(
        run=lambda work: (work(backend), None),
        execution=lambda state=None: {
            'backend': 'pytorch',
            'device': 'cpu',
            'adapter': None,
            'precision': 'float32',
            'gpuLost': False,
        },
    )
    detector.assets = types.SimpleNamespace(entry={'revision': 'r', 'layoutRevision': 'l', 'name': 'PP', 'license': 'Apache-2.0'})
    return detector


def page():
    image = Image.new('RGB', (400, 400), 'white')
    image.paste('black', (30, 30, 50, 200))
    image.paste('black', (300, 30, 320, 200))
    return image


GOOD = [[25, 25], [55, 25], [55, 205], [25, 205]]
GOOD2 = [[295, 25], [325, 25], [325, 205], [295, 205]]


def line_ids(output):
    return [line['id'] for region in output['regions'] for line in region['textLines']]


class PPDegenerateLineTests(unittest.TestCase):
    def test_degenerate_lines_are_dropped_and_the_others_kept_in_order(self):
        for bad in ([[100, 100], [150, 150], [200, 200], [120, 120]],       # collinear: no area
                    [[100, 100], [200, 100], [100, 150], [200, 150]],       # crossed (bow tie)
                    [[100, 100], [200, 100], [200, 100.004], [100, 100.004]],  # under 1 px²
                    [[100, 100], [200, 100], [150, 120], [150, 200]]):     # area but not convex
            with self.subTest(bad=bad):
                output = pp_detector([GOOD, bad, GOOD2]).detect(page())
                # As with the two good lines alone (read right to left), keeping their own IDs.
                self.assertEqual(line_ids(pp_detector([GOOD, GOOD2]).detect(page())), ['p2', 'p1'])
                self.assertEqual(line_ids(output), ['p3', 'p1'])

    def test_sliver_on_the_page_edge_is_dropped(self):
        # Convex and 24 px² once clamped, but every corner rounds onto row 400, past the page.
        sliver = [[80, 399.6], [320, 399.6], [320, 400.2], [80, 400.2]]
        output = pp_detector([GOOD, sliver]).detect(page())
        self.assertEqual(line_ids(output), ['p1'])
        with self.assertRaisesRegex(ValueError, 'Degenerate'):
            pp_layout.adapt(page(), {'regions': [{'id': 's', 'polygon': [[x/4*10, min(1000, y/4*10)] for x, y in sliver]}]})

    def test_layout_keeps_the_precision_of_its_pixel_corners(self):
        # Splitting out the drop rule must not round the corners adapt rasterizes to float32:
        # on a 333 px page, x = 3.4999999… would become 3.5 and move the mask by a pixel.
        x = float(np.float32(3.5/333*1000))
        points = [[x, 100], [600, 100], [600, 900], [x, 900]]
        pixels = pp_layout._polygon(points, 333, 400)
        self.assertEqual(pixels.dtype, np.float64)
        self.assertTrue(np.array_equal(pixels, np.array(points, np.float32)*[333/1000, 400/1000]))

    def test_non_finite_score_fails_the_page_even_beside_a_dropped_line(self):
        detector = pp_detector([], polygons_fn=lambda image: {
            'boxes': np.asarray([GOOD, [[100, 100], [150, 150], [200, 200], [120, 120]]], np.float64),
            'scores': np.asarray([.9, float('nan')])})
        with self.assertRaisesRegex(ValueError, 'PP trả đa giác không hợp lệ'):
            detector.detect(page())

    def test_a_kept_line_on_a_half_pixel_edge_is_rasterized_as_the_drop_rule_saw_it(self):
        # x = 124.5…125 on a 125 px page: rounding before or after moving to the crop
        # differs (round half to even); the line must not reach ink reading with no pixel.
        image = Image.new('RGB', (125, 100), 'white')
        image.paste('black', (123, 25, 125, 75))
        edge = [[996.0, 250.0], [1000.0, 250.0], [1000.0, 750.0], [996.0, 750.0]]
        self.assertFalse(pp_layout.is_degenerate(edge, 125, 100))
        good = [[x/125*1000, y/100*1000] for x, y in [[10, 20], [30, 20], [30, 80], [10, 80]]]
        output = pp_layout.adapt(image, {'regions': [{'id': 'e', 'polygon': edge}, {'id': 'g', 'polygon': good}]})
        self.assertEqual(sorted(l['id'] for r in output['regions'] for l in r['textLines']), ['e', 'g'])

    def test_confidence_out_of_range_fails_even_beside_a_dropped_line(self):
        bow_tie = [[100, 100], [200, 100], [100, 150], [200, 150]]
        detector = pp_detector([], polygons_fn=lambda image: {
            'boxes': np.asarray([GOOD, bow_tie], np.float64), 'scores': np.asarray([.9, 1.2])})
        with self.assertRaisesRegex(ValueError, 'PP trả đa giác không hợp lệ'):
            detector.detect(page())

    def test_boxes_without_scores_fail_the_page(self):
        detector = pp_detector([], polygons_fn=lambda image: {
            'boxes': np.asarray([GOOD, GOOD2], np.float64), 'scores': np.asarray([.9])})
        with self.assertRaisesRegex(ValueError, 'PP trả đa giác không hợp lệ'):
            detector.detect(page())

    def test_only_degenerate_lines_give_an_empty_page_not_an_error(self):
        output = pp_detector([[[100, 100], [150, 150], [200, 200], [120, 120]]]).detect(page())
        self.assertEqual(output['regions'], [])

    def test_non_finite_coordinates_still_fail_the_page(self):
        for value in (float('nan'), float('inf')):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'PP trả đa giác không hợp lệ'):
                pp_detector([GOOD, [[value, 100], [200, 100], [200, 150], [100, 150]]]).detect(page())

    def test_the_drop_rule_is_the_layout_rule(self):
        # The detector keeps exactly what adapt accepts: a kept line never fails adapt.
        thin = [[100, 100], [200, 100], [200, 100.004], [100, 100.004]]
        normalized = [[x/400*1000, y/400*1000] for x, y in thin]
        self.assertTrue(pp_layout.is_degenerate(normalized, 400, 400))
        self.assertFalse(pp_layout.is_degenerate([[x/400*1000, y/400*1000] for x, y in GOOD], 400, 400))
        with self.assertRaises(ValueError):
            pp_layout.is_degenerate([[0, 0]]*3, 400, 400)


def rect(x, y, w, h):
    return [[x, y], [x+w, y], [x+w, y+h], [x, y+h]]


def ctd_detect(image, lines, raw_polygons=None, grouped=None, blk=None, scores=None, seg_nan=False):
    """The CTD adapter with the network and the vendored post-processing faked:
    one block holding `lines` (pixel quadrilaterals) on a 1024×1024 page."""
    import cv2
    from ctd_adapter import CTDAdapter
    detector = object.__new__(CTDAdapter)
    detector.cv, detector.np, detector.lock = cv2, np, threading.Lock()
    detector.manifest = {'revision': 'r', 'modelSha256': 's'}
    detector.letterbox = lambda rgb, **kwargs: (rgb, None, (0, 0))
    ink = (np.asarray(image).min(axis=2) < 128).astype(np.float32)
    if seg_nan:
        ink[0, 0] = float('nan')
    outputs = {'blk': np.asarray([blk], np.float32) if blk else np.zeros((1, 0, 7), np.float32), 'seg': ink[None, None], 'det': np.zeros((1, 2, 1024, 1024), np.float32)}
    detector.names = list(outputs)
    detector.net = types.SimpleNamespace(setInput=lambda blob: None, forward=lambda names: [outputs[n] for n in names])
    polygons = np.asarray(raw_polygons if raw_polygons is not None else [l for l in lines], np.float64)
    confidence = np.asarray(scores if scores is not None else [1.]*len(polygons), np.float64)
    detector.extract_lines = lambda size, maps: ([polygons], [confidence])
    block = types.SimpleNamespace(xyxy=[0, 0, 1024, 1024], vertical=True, lines_array=lambda: np.asarray(lines, np.int64))
    detector.group_output = lambda boxes, polygons, *rest: (grouped.append(polygons) if grouped is not None else None) or [block]
    return detector.detect(Image.fromarray(image))


class CTDDegenerateLineTests(unittest.TestCase):
    def test_degenerate_lines_are_dropped(self):
        for bad in ([[50, 10], [60, 20], [70, 30], [55, 15]], [[100, 10], [200, 10], [200, 10.005], [100, 10.005]]):
            with self.subTest(bad=bad):
                result = build_layout([{'xyxy': [0, 0, 300, 500], 'lines': [rect(10, 10, 30, 400), bad], 'vertical': True}], 300, 500)
                self.assertEqual(len(result['hierarchy']['lines']), 1)
                self.assertEqual(len(result['regions'][0]['textLines']), 1)

    def test_block_of_only_degenerate_lines_is_removed(self):
        result = build_layout([{'xyxy': [0, 0, 300, 500], 'lines': [[[50, 10], [60, 20], [70, 30], [55, 15]]], 'vertical': True},
                               {'xyxy': [0, 0, 300, 500], 'lines': [rect(100, 10, 30, 400)], 'vertical': True}], 300, 500)
        self.assertEqual(len(result['regions']), 1)

    def test_degenerate_line_does_not_give_its_ink_to_the_block(self):
        image = np.full((1024, 1024, 3), 255, np.uint8)
        image[100:600, 100:130] = 0                       # a black line
        for i in range(200):                              # a red diagonal: collinear corners, no area
            image[100+i-2:100+i+3, 200+i-2:200+i+3] = (220, 0, 0)
        diagonal = [[200, 100], [300, 200], [399, 299], [250, 150]]
        black = rect(100, 100, 30, 500)
        with_diagonal = ctd_detect(image, [diagonal, black])
        self.assertEqual(with_diagonal['regions'], ctd_detect(image, [black])['regions'])
        self.assertNotIn('ocrInk', with_diagonal['regions'][0])

    def test_degenerate_line_never_reaches_the_grouping(self):
        seen = []
        ctd_detect(np.full((1024, 1024, 3), 255, np.uint8), [rect(100, 100, 30, 500)],
                   raw_polygons=[rect(100, 100, 30, 500), [[205, 100], [205.4, 100], [205.4, 500], [205, 500]]], grouped=seen)
        self.assertEqual([p.tolist() for p in seen[0]], [rect(100, 100, 30, 500)])

    def test_line_under_one_pixel_is_measured_before_the_cast_to_whole_pixels(self):
        # On a 128 px page a 7×7 cell of the 1024 grid is 0.766 px²; cast to whole pixels it would be 1×1.
        seen = []
        image = np.full((128, 128, 3), 255, np.uint8)
        good = rect(100, 100, 300, 600)
        ctd_detect(image, [rect(12, 12, 38, 75)], raw_polygons=[good, rect(201, 201, 7, 7)], grouped=seen)
        self.assertEqual([p.tolist() for p in seen[0]], [rect(12, 12, 38, 75)])

    def test_malformed_lines_fail_even_when_their_confidence_drops_them(self):
        image = np.full((1024, 1024, 3), 255, np.uint8)
        for raw, scores in (([rect(100, 100, 30, 500)], [float('nan')]),
                            ([rect(100, 100, 30, 500), rect(200, 100, 30, 500)], [.9]),
                            ([[[0, 0], [5, 0], [5, 5]]], [.3])):
            with self.subTest(scores=scores), self.assertRaisesRegex(ValueError, 'finite quadrilateral'):
                ctd_detect(image, [rect(100, 100, 30, 500)], raw_polygons=raw, scores=scores)

    def test_non_finite_text_map_fails(self):
        with self.assertRaisesRegex(ValueError, 'non-finite text maps'):
            ctd_detect(np.full((1024, 1024, 3), 255, np.uint8), [rect(100, 100, 30, 500)], seg_nan=True)

    def test_non_finite_block_from_the_model_fails(self):
        for value in (float('nan'), float('inf')):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'non-finite'):
                ctd_detect(np.full((1024, 1024, 3), 255, np.uint8), [rect(100, 100, 30, 500)], blk=[[value, 200, 50, 100, .9, .9, .1]])

    def test_non_finite_line_from_the_model_fails_before_any_cast(self):
        with self.assertRaisesRegex(ValueError, 'finite'):
            ctd_detect(np.full((1024, 1024, 3), 255, np.uint8), [rect(100, 100, 30, 500)], raw_polygons=[[[float('nan'), 0], [1, 0], [1, 1], [0, 1]]])

    def test_non_finite_line_still_fails(self):
        with self.assertRaises(ValueError):
            build_layout([{'xyxy': [0, 0, 300, 500], 'lines': [[[float('nan'), 10], [60, 20], [70, 30], [55, 15]]], 'vertical': True}], 300, 500)


class KeptAreaTests(unittest.TestCase):
    def test_a_kept_line_that_covers_no_pixel_keeps_its_region_box(self):
        from restorer import kept_area
        # A 3 px² line along the bottom edge of a 60×100 page: every corner rounds onto row 100.
        sliver = [[x/60*1000, y/100*1000] for x, y in [[54, 99.6], [60, 99.6], [60, 100], [55, 100]]]
        kept = kept_area((60, 100), [{'box': [800, 900, 200, 100], 'textLines': [{'id': 'l', 'polygon': sliver}]}])
        self.assertTrue(kept[90:100, 48:60].all())


class Model:
    def __init__(self, text='文字'):
        self.calls, self.text = [], text

    def read_many(self, images):
        self.calls.append([image.size for image in images])
        return [{'text': self.text} for _ in images]


THIN = {'id': 'thin', 'polygon': [[0, 0], [500, 0], [500, 10], [0, 10]]}  # 1 px high on a 100 px page
WIDE = {'id': 'wide', 'polygon': [[0, 100], [500, 100], [500, 900], [0, 900]]}
RIGHT = {'id': 'r2', 'box': [500, 0, 500, 1000], 'textLines': [{'id': 'l3', 'polygon': [[500, 0], [900, 0], [900, 1000], [500, 1000]]}]}


class TooSmallLineTests(unittest.TestCase):
    def test_region_with_a_line_too_small_is_skipped_whole_and_costs_no_ocr(self):
        for lines in ([THIN, WIDE], [WIDE, THIN]):
            with self.subTest(order=[l['id'] for l in lines]):
                model = Model()
                result = recognize_regions(Image.new('RGB', (100, 100), 'white'),
                                           [{'id': 'r1', 'box': [0, 0, 500, 1000], 'textLines': lines}, RIGHT], model)
                self.assertEqual(result, {'regions': [{'id': 'r2', 'original': '文字'}], 'skippedRegions': ['r1']})
                self.assertEqual(model.calls, [[(40, 100)]])

    def test_empty_box_crop_skips_the_region(self):
        model = Model()
        result = recognize_regions(Image.new('RGB', (100, 100), 'white'),
                                   [{'id': 'r1', 'box': [0, 0, 4, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}], model)
        self.assertEqual(result['skippedRegions'], ['r1'])
        self.assertEqual([r['id'] for r in result['regions']], ['r2'])
        self.assertEqual(model.calls, [[(50, 100)]])

    def test_malformed_ink_fails_even_on_a_region_that_would_be_skipped(self):
        for ink in ('#zzzzzz', 'red', '#c80000' + chr(10), 7):
            with self.subTest(ink=ink), self.assertRaisesRegex(ValueError, 'Màu mực OCR'):
                recognize_regions(Image.new('RGB', (100, 100), 'white'),
                                  [{'id': 'r1', 'box': [0, 0, 4, 1000], 'ocrInk': ink}, {'id': 'r2', 'box': [500, 0, 500, 1000]}], Model())

    def test_line_that_cannot_be_straightened_skips_its_region(self):
        # Clamping a slanted line onto the page corner merged two corners: area, but no perspective transform.
        model = Model()
        merged = {'id': 'm', 'polygon': [[0, 0], [0, 0], [200, 50], [50, 200]]}
        result = recognize_regions(Image.new('RGB', (100, 100), 'white'),
                                   [{'id': 'r1', 'box': [0, 0, 500, 1000], 'textLines': [merged]}, RIGHT], model)
        self.assertEqual(result, {'regions': [{'id': 'r2', 'original': '文字'}], 'skippedRegions': ['r1']})
        self.assertEqual(model.calls, [[(40, 100)]])

    def test_large_line_with_a_nearly_flat_corner_is_read(self):
        # Convex, about 400 px², a 28×28 crop; its first three corners are almost (not) in a row.
        model = Model()
        flat = {'id': 'f', 'polygon': [[100, 0], [300, 0], [499.8, 0.2], [299.8, 200]]}
        result = recognize_regions(Image.new('RGB', (100, 100), 'white'), [{'id': 'r1', 'box': [0, 0, 600, 300], 'textLines': [flat]}], model)
        self.assertEqual(result['skippedRegions'], [])
        self.assertEqual(model.calls, [[(28, 28)]])

    def test_empty_column_skips_its_region_before_the_budget_counts_its_crops(self):
        # The right column (read first) would be one job too many; the left one is empty once rounded.
        columns = {'id': 'r1', 'box': [0, 0, 500, 1000], 'layout': 'vertical-columns',
                   'ocrParts': [[0.4, 0, 499.6, 1000], [0, 0, 0.4, 1000]]}
        image = Image.new('RGB', (1000, 100), 'white')
        image.paste('black', (600, 10, 700, 90))  # so the two crops differ and are not one job
        with unittest.mock.patch.object(ocr_jobs, 'MAX_JOBS', 1):
            result = recognize_regions(image, [{'id': 'r0', 'box': [500, 0, 500, 1000]}, columns], Model())
        self.assertEqual(result, {'regions': [{'id': 'r0', 'original': '文字'}], 'skippedRegions': ['r1']})

    def test_page_with_only_too_small_lines_still_fails(self):
        with self.assertRaisesRegex(ValueError, 'không đọc được vùng nào'):
            recognize_regions(Image.new('RGB', (100, 100), 'white'),
                              [{'id': 'r1', 'box': [0, 0, 500, 1000], 'textLines': [THIN]}], Model())

    def test_other_crop_errors_still_fail_the_page(self):
        with unittest.mock.patch.object(ocr_jobs, 'crop_text_line', side_effect=ValueError('Text line crop too large.')):
            with self.assertRaisesRegex(ValueError, 'too large'):
                recognize_regions(Image.new('RGB', (100, 100), 'white'), [RIGHT], Model())

    def test_whole_region_crop_too_small_keeps_the_line_reading(self):
        # Two readable lines with the region's ink; only the whole-region alternative is empty.
        image = Image.new('RGB', (100, 100), 'white')
        image.paste((200, 0, 0), (5, 10, 15, 90))
        image.paste((200, 0, 0), (30, 10, 40, 90))
        region = {'id': 'r1', 'box': [0, 0, 500, 1000], 'ocrInk': '#c80000',
                  'textLines': [{'id': 'a', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                                {'id': 'b', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]}]}
        real_box_crop = ocr_jobs.box_crop

        def box_crop(image, box):
            return Image.new('RGB', (0, 5)) if box == region['box'] else real_box_crop(image, box)
        model = Model()
        with unittest.mock.patch.object(ocr_jobs, 'box_crop', box_crop):
            result = recognize_regions(image, [region], model)
        self.assertEqual(len(model.calls), 1)
        self.assertEqual(len(model.calls[0]), 1)  # the two identical line crops are one job
        self.assertEqual(result, {'regions': [{'id': 'r1', 'original': '文字\n文字'}], 'skippedRegions': []})

    def test_empty_box_crop_with_ink_skips_the_region(self):
        model = Model()
        image = Image.new('RGB', (100, 100), 'white')
        image.paste((200, 0, 0), (60, 10, 90, 90))
        result = recognize_regions(image, [{'id': 'r1', 'box': [0, 0, 4, 1000], 'ocrInk': '#c80000'},
                                           {'id': 'r2', 'box': [500, 0, 500, 1000], 'ocrInk': '#c80000'}], model)
        self.assertEqual(result['skippedRegions'], ['r1'])
        self.assertEqual([r['id'] for r in result['regions']], ['r2'])

    def test_a_line_too_large_fails_the_page_whatever_the_line_order(self):
        # 1 px high line and a line whose crop is over 40 million pixels, in either order.
        image = Image.new('RGB', (7000, 7000), 'white')
        huge = {'id': 'huge', 'polygon': [[0, 0], [1000, 0], [1000, 1000], [0, 1000]]}
        thin = {'id': 'thin', 'polygon': [[0, 0], [500, 0], [500, 0.1], [0, 0.1]]}
        for lines in ([thin, huge], [huge, thin]):
            with self.subTest(order=[l['id'] for l in lines]), self.assertRaisesRegex(ValueError, 'too large'):
                recognize_regions(image, [{'id': 'r1', 'box': [0, 0, 1000, 1000], 'textLines': lines}], Model())

    def test_line_exactly_two_pixels_is_read(self):
        two = {'id': 'two', 'polygon': [[0, 0], [500, 0], [500, 20], [0, 20]]}  # 2 px high on a 100 px page
        model = Model()
        result = recognize_regions(Image.new('RGB', (100, 100), 'white'), [{'id': 'r1', 'box': [0, 0, 500, 1000], 'textLines': [two]}], model)
        self.assertEqual(result['skippedRegions'], [])
        self.assertEqual(model.calls, [[(50, 2)]])

class EngineTextLimitTests(unittest.TestCase):
    """The engine refuses a reading over 4000 UTF-16 units for the whole page
    (crates/core/src/contracts.rs MAX_TEXT): such a region is skipped instead."""
    def read(self, text):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))

        class Texts:
            def read_many(self, images):
                return [{'text': text}, {'text': 'OK'}]
        return recognize_regions(image, [{'id': 'r1', 'box': [0, 0, 500, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}], Texts())

    def test_reading_over_the_limit_is_skipped(self):
        for text in ('あ'*4001, '𠀋'*2000+'あ'):
            with self.subTest(length=len(text)):
                self.assertEqual(self.read(text), {'regions': [{'id': 'r2', 'original': 'OK'}], 'skippedRegions': ['r1']})

    def test_reading_at_the_limit_is_kept(self):
        for text in ('あ'*4000, '𠀋'*2000):
            with self.subTest(length=len(text)):
                self.assertEqual(self.read(text)['skippedRegions'], [])

    def test_joined_lines_over_the_limit_skip_the_region(self):
        # 25 lines cut at 161 characters: 25*161 + 24 line breaks = 4049 units.
        lines = [{'id': f'l{i}', 'polygon': [[i*20, 0], [i*20+15, 0], [i*20+15, 1000], [i*20, 1000]]} for i in range(25)]
        result = recognize_regions(Image.new('RGB', (1000, 100), 'white'),
                                   [{'id': 'r1', 'box': [0, 0, 500, 1000], 'textLines': lines}, {'id': 'r2', 'box': [500, 0, 500, 1000]}],
                                   Model('あ'*161))
        self.assertEqual(result, {'regions': [{'id': 'r2', 'original': 'あ'*161}], 'skippedRegions': ['r1']})

    def test_alternative_over_the_limit_is_dropped_but_the_region_kept(self):
        # The whole-region reading is short; the line-by-line alternative is 4049 units.
        lines = [{'id': f'l{i}', 'polygon': [[i*20, 0], [i*20+15, 0], [i*20+15, 1000], [i*20, 1000]]} for i in range(25)]

        class BySize:
            def read_many(self, images):
                return [{'text': '全体' if image.width >= 400 else 'あ'*161} for image in images]
        with unittest.mock.patch('text_style.normalize_ink', side_effect=lambda crop, ink: crop):
            result = recognize_regions(Image.new('RGB', (1000, 100), 'white'),
                                       [{'id': 'r1', 'box': [0, 0, 500, 1000], 'ocrInk': '#000000', 'textLines': lines}], BySize())
        self.assertEqual(result, {'regions': [{'id': 'r1', 'original': '全体'}], 'skippedRegions': []})


class CutWholeReadingTests(unittest.TestCase):
    """A multi-line region with ink is also read whole; NAR may cut that reading at 160 characters."""
    def read(self, whole_cut, line_cut):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste((200, 0, 0), (5, 10, 15, 90))
        image.paste((200, 0, 0), (30, 12, 40, 88))
        region = {'id': 'r1', 'box': [0, 0, 500, 1000], 'ocrInk': '#c80000',
                  'textLines': [{'id': 'a', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                                {'id': 'b', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]}]}

        class Reads:
            def read_many(self, images):
                # Line crops are 20 px wide, the whole-region crop 50 px.
                return [{'text': 'W'*161, 'cut': whole_cut} if image.width == 50 else {'text': 'L'*75, 'cut': line_cut} for image in images]
        return recognize_regions(image, [region], Reads())['regions'][0]

    def test_cut_whole_reading_never_replaces_the_lines(self):
        # Lines read to their end, or cut themselves: the line-by-line reading keeps what the whole one lost.
        for line_cut in (False, True):
            with self.subTest(line_cut=line_cut):
                self.assertEqual(self.read(whole_cut=True, line_cut=line_cut), {'id': 'r1', 'original': 'L'*75 + chr(10) + 'L'*75})

    def test_whole_reading_still_wins_when_it_is_not_cut(self):
        for line_cut in (False, True):
            with self.subTest(line_cut=line_cut):
                self.assertEqual(self.read(whole_cut=False, line_cut=line_cut)['original'], 'W'*161)

def onnx_nar(rows, backend_name='cpu', run_error=None):
    backend = object.__new__(OnnxOCR)
    backend.candidate = (
        DeviceCandidate('cpu', 0, 'cpu', 'CPU', 'cpu')
        if backend_name == 'cpu'
        else DeviceCandidate('directml', 0, 'intel', 'Intel GPU', 'dxgi:0')
    )
    values = {'P': np.zeros((1, 2)), 'V': np.zeros((1, 2)), 'R': np.zeros((1, 2)), 'C': np.zeros((1, 2))}
    backend.assets = types.SimpleNamespace(model='nar-r16', vocab=Vocab(), preprocess=types.SimpleNamespace(
        empty_inputs=lambda n: values, preprocess=lambda image, inputs: None))
    queue = list(rows)

    def run(_names, _inputs):
        if run_error is not None:
            raise run_error
        return [np.asarray([queue.pop(0)], np.int64)]

    backend._session = lambda shape: types.SimpleNamespace(run=run)
    backend.runtime_errors = ()
    backend.lock, backend.closed = threading.RLock(), False
    return backend


def native_nar(rows):
    backend = object.__new__(NativeCudaOCR)
    backend.candidate = DeviceCandidate('cuda-native', 0, 'nvidia', 'GPU', 'cuda:0')
    backend.assets = types.SimpleNamespace(model='nar-r16', vocab=Vocab())
    backend.obj = types.SimpleNamespace(ids=lambda images: np.asarray(rows))
    backend.api = types.SimpleNamespace(device='cpu', synchronize=lambda device: None)
    backend.lock, backend.closed = threading.RLock(), False
    return backend


FULL = [7]*161
ENDED = [3, 4, EOS] + [EOS]*158


class NARLengthLimitTests(unittest.TestCase):
    def check(self, backend):
        log = io.StringIO()
        image = Image.new('RGB', (32, 64), 'white')
        with contextlib.redirect_stderr(log):
            results = backend.read_many([image, image, image])
        self.assertEqual([r['text'] for r in results], [Vocab.chars[7]*161, Vocab.chars[3]+Vocab.chars[4], Vocab.chars[7]*161])
        self.assertEqual([r['cut'] for r in results], [True, False, True])
        text = log.getvalue()
        self.assertEqual(text.count('\n'), 1, text)
        self.assertIn('NAR', text)
        self.assertIn('2 line', text)
        self.assertNotIn(Vocab.chars[7], text)
        self.assertTrue(text.isascii())

    def test_onnx_returns_cut_text_and_logs_a_count(self):
        self.check(onnx_nar([FULL, ENDED, FULL]))

    def test_native_returns_cut_text_and_logs_a_count(self):
        self.check(native_nar([FULL, ENDED, FULL]))

    def test_no_log_when_every_line_ends(self):
        for backend in (onnx_nar([ENDED]), native_nar([ENDED])):
            log = io.StringIO()
            with contextlib.redirect_stderr(log):
                backend.read_many([Image.new('RGB', (32, 64), 'white')])
            self.assertEqual(log.getvalue(), '')

    def test_native_rows_of_the_wrong_shape_fail(self):
        for rows in ([[7, 7]], [FULL, FULL], [[EOS+1]*161], [[-1]*161], [[7.0]*161]):
            with self.subTest(rows=len(rows)), self.assertRaises(BackendUnavailable):
                native_nar(rows).read_many([Image.new('RGB', (32, 64), 'white')])

    def test_a_failing_log_keeps_the_readings(self):
        class Full(io.StringIO):
            def write(self, text):
                raise OSError(28, 'No space left on device')
        for backend in (onnx_nar([FULL]), native_nar([FULL])):
            with contextlib.redirect_stderr(Full()):
                results = backend.read_many([Image.new('RGB', (32, 64), 'white')])
            self.assertEqual(results[0]['text'], Vocab.chars[7]*161)

    @unittest.skipUnless(os.environ.get('MANGA_LENS_NAR_DIR'), 'set MANGA_LENS_NAR_DIR to the pinned nar-r16 folder of a portable build')
    def test_the_pinned_decoder_returns_all_161_characters_without_end_of_text(self):
        # The cut text is what the pinned vocabulary gives, not this test's stand-in.
        folder = Path(os.environ['MANGA_LENS_NAR_DIR'])
        sys.path.insert(0, str(folder))
        try:
            from manga_ocr_nar_small.vocab import Vocab as Pinned
        finally:
            sys.path.remove(str(folder))
        vocab = Pinned(folder/'nar_vocabulary_6817.json')
        self.assertEqual(vocab.eos, EOS)
        self.assertEqual(vocab.decode([FULL]), [vocab.chars[7]*161])
        self.assertEqual(vocab.decode([ENDED]), [vocab.chars[3]+vocab.chars[4]])

    def test_invalid_ids_still_fail(self):
        with self.assertRaisesRegex(ValueError, 'Invalid NAR result'):
            onnx_nar([[EOS+1]*161], backend_name='cpu').read_many([Image.new('RGB', (32, 64), 'white')])

    def test_directml_invalid_ids_and_runtime_error_raise_backend_unavailable(self):
        image = Image.new('RGB', (32, 64), 'white')
        for bad in ([7, 7], [EOS+1]*161, [-1]*161):
            with self.subTest(bad=bad[0]), self.assertRaises(BackendUnavailable):
                onnx_nar([bad], backend_name='directml').read_many([image])
        with self.assertRaises(BackendUnavailable):
            onnx_nar([], backend_name='directml', run_error=RuntimeError('dml failed')).read_many([image])


if __name__ == '__main__':
    unittest.main()
