import gc
import importlib.util
import sys
import tracemalloc
import unittest
import weakref
from pathlib import Path

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
from ocr_jobs import recognize_regions
from text_style import normalize_ink


def _track_array_exports(image):
    """Subclass `image`'s PIL class so each numpy `__array_interface__` read is counted."""
    count = [0]
    base = image.__class__

    class TrackedImage(base):
        @property
        def __array_interface__(self):
            count[0] += 1
            return super().__array_interface__

    image.__class__ = TrackedImage
    return count


def _track_warp_sources(test_case):
    """Wrap `cv2.warpPerspective` to record `weakref.ref(src)` for each call, restoring on cleanup."""
    import cv2

    refs = []
    real_warp = cv2.warpPerspective

    def wrapped_warp(src, *args, **kwargs):
        refs.append(weakref.ref(src))
        return real_warp(src, *args, **kwargs)

    cv2.warpPerspective = wrapped_warp
    test_case.addCleanup(setattr, cv2, 'warpPerspective', real_warp)
    return refs


def _reference_line_crop(image, polygon):
    """Independent perspective crop matching the spec (cv2 on np.asarray(image))."""
    import cv2
    import numpy as np

    points = np.asarray(
        [[p[0] / 1000 * image.width, p[1] / 1000 * image.height] for p in polygon],
        dtype=np.float32,
    )
    width = round(max(float(np.linalg.norm(points[1] - points[0])), float(np.linalg.norm(points[2] - points[3]))))
    height = round(max(float(np.linalg.norm(points[3] - points[0])), float(np.linalg.norm(points[2] - points[1]))))
    target = np.asarray([[0, 0], [width - 1, 0], [width - 1, height - 1], [0, height - 1]], dtype=np.float32)
    matrix = cv2.getPerspectiveTransform(points, target)
    pixels = cv2.warpPerspective(
        np.asarray(image),
        matrix,
        (width, height),
        flags=cv2.INTER_LINEAR,
        borderMode=cv2.BORDER_REPLICATE,
    )
    return Image.fromarray(pixels)


def _reference_box_pixels(image, box):
    x, y, w, h = box
    return (
        round(x / 1000 * image.width),
        round(y / 1000 * image.height),
        round((x + w) / 1000 * image.width),
        round((y + h) / 1000 * image.height),
    )


def _make_textured_image(mode, width=200, height=160, seed=7):
    """Deterministic gradient + noise image so a 1-pixel shift changes crop bytes."""
    import numpy as np

    rng = np.random.RandomState(seed)
    y, x = np.indices((height, width))
    gx = (x * 255) // width
    gy = (y * 255) // height
    if mode == 'L':
        arr = ((gx + gy) // 2 + rng.randint(0, 40, (height, width))) % 256
    elif mode == 'RGB':
        r = (gx + rng.randint(0, 40, (height, width))) % 256
        g = (gy + rng.randint(0, 40, (height, width))) % 256
        b = (((gx + gy) // 2) + rng.randint(0, 40, (height, width))) % 256
        arr = np.stack([r, g, b], axis=-1)
    elif mode == 'RGBA':
        r = (gx + rng.randint(0, 40, (height, width))) % 256
        g = (gy + rng.randint(0, 40, (height, width))) % 256
        b = (((gx + gy) // 2) + rng.randint(0, 40, (height, width))) % 256
        a = (200 + rng.randint(0, 56, (height, width))) % 256
        arr = np.stack([r, g, b, a], axis=-1)
    else:
        raise ValueError(f'Unsupported mode: {mode}')
    return Image.fromarray(arr.astype('uint8'), mode=mode)


@unittest.skipUnless(importlib.util.find_spec('cv2'), 'Line crop tests require cv2')
class PageLineCropTests(unittest.TestCase):
    def test_multiline_regions_export_page_bytes_once(self):
        """3 regions with 2-3 textLines each export the page PIL image to numpy exactly once."""
        image = _make_textured_image('RGB', width=200, height=200, seed=1)
        exports = _track_array_exports(image)
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 300, 1000],
                'textLines': [
                    {'id': 'l1', 'polygon': [[10, 50], [100, 50], [100, 950], [10, 950]]},
                    {'id': 'l2', 'polygon': [[150, 50], [250, 50], [250, 950], [150, 950]]},
                ],
            },
            {
                'id': 'r2',
                'box': [300, 0, 400, 1000],
                'textLines': [
                    {'id': 'l3', 'polygon': [[310, 50], [390, 50], [390, 950], [310, 950]]},
                    {'id': 'l4', 'polygon': [[420, 50], [500, 50], [500, 950], [420, 950]]},
                    {'id': 'l5', 'polygon': [[530, 50], [610, 50], [610, 950], [530, 950]]},
                ],
            },
            {
                'id': 'r3',
                'box': [700, 0, 300, 1000],
                'textLines': [
                    {'id': 'l6', 'polygon': [[710, 50], [810, 50], [810, 950], [710, 950]]},
                    {'id': 'l7', 'polygon': [[850, 50], [950, 50], [950, 950], [850, 950]]},
                ],
            },
        ]
        crops = []

        def fake_ocr(crop):
            crops.append(crop)
            return '検証'

        result = recognize_regions(image, regions, fake_ocr)
        self.assertEqual(len(crops), 7)
        self.assertEqual(len(result['regions']), 3)
        self.assertEqual(exports[0], 1)

    def test_box_only_regions_never_export_page_bytes(self):
        """A page with only box regions (no textLines) exports page bytes 0 times."""
        image = _make_textured_image('RGB', width=200, height=200, seed=2)
        exports = _track_array_exports(image)
        regions = [
            {'id': 'r1', 'box': [0, 0, 500, 1000]},
            {'id': 'r2', 'box': [500, 0, 500, 1000]},
        ]
        result = recognize_regions(image, regions, lambda crop: '検証')
        self.assertEqual(len(result['regions']), 2)
        self.assertEqual(exports[0], 0)

    def test_all_line_regions_too_small_skip_without_exporting_page_bytes(self):
        """When every textLines region has a <2px line, all are skipped and page exports 0 times."""
        image = Image.new('RGB', (200, 200), 'white')
        exports = _track_array_exports(image)
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 300, 1000],
                'textLines': [
                    {'id': 'l1', 'polygon': [[10, 50], [100, 50], [100, 950], [10, 950]]},
                    # 4/1000 * 200 = 0.8 -> round = 1 px (< 2 px)
                    {'id': 'l2', 'polygon': [[150, 50], [154, 50], [154, 950], [150, 950]]},
                ],
            },
            {
                'id': 'r2',
                'box': [300, 0, 300, 1000],
                'textLines': [
                    {'id': 'l3', 'polygon': [[310, 50], [500, 50], [500, 54], [310, 54]]},
                ],
            },
            # Readable box region so the page succeeds.
            {'id': 'r3', 'box': [600, 0, 400, 1000]},
        ]
        result = recognize_regions(image, regions, lambda crop: '検証')
        self.assertEqual(result['skippedRegions'], ['r1', 'r2'])
        self.assertEqual(result['regions'], [{'id': 'r3', 'original': '検証'}])
        self.assertEqual(exports[0], 0)

    def test_second_call_on_mutated_image_reads_new_pixels(self):
        """Calling recognize_regions again after mutating the same PIL Image reflects the new pixels."""
        image = Image.new('RGB', (100, 100), 'white')
        exports = _track_array_exports(image)
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 1000, 1000],
                'textLines': [{'id': 'l1', 'polygon': [[100, 100], [500, 100], [500, 900], [100, 900]]}],
            }
        ]
        seen_crops = []

        def fake_ocr(crop):
            seen_crops.append(crop)
            return '検証'

        recognize_regions(image, regions, fake_ocr)
        image.paste((255, 0, 0), (0, 0, 100, 100))
        recognize_regions(image, regions, fake_ocr)

        self.assertEqual(exports[0], 2)
        self.assertEqual(len(seen_crops), 2)
        self.assertNotEqual(seen_crops[0].tobytes(), seen_crops[1].tobytes())
        self.assertEqual(seen_crops[1].getpixel((0, 0)), (255, 0, 0))

    def test_b_crops_match_independent_reference_bytes_and_modes(self):
        """Straight, slanted, and edge-touching lines in RGB, L, and RGBA match reference byte-for-byte."""
        straight = [[50, 100], [200, 100], [200, 800], [50, 800]]
        slanted = [[300, 120], [450, 80], [520, 780], [360, 830]]
        edge_touching = [[880, 600], [1000, 600], [1000, 1000], [880, 1000]]
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 1000, 1000],
                'textLines': [
                    {'id': 'l_straight', 'polygon': straight},
                    {'id': 'l_slanted', 'polygon': slanted},
                    {'id': 'l_edge', 'polygon': edge_touching},
                ],
            }
        ]
        for mode in ('RGB', 'L', 'RGBA'):
            with self.subTest(mode=mode):
                image = _make_textured_image(mode, width=200, height=160, seed=11)
                expected = [
                    _reference_line_crop(image, poly)
                    for poly in (straight, slanted, edge_touching)
                ]
                received = []

                def fake_ocr(crop):
                    received.append((crop.mode, crop.size, crop.tobytes()))
                    return '検証'

                recognize_regions(image, regions, fake_ocr)
                self.assertEqual(
                    received,
                    [(c.mode, c.size, c.tobytes()) for c in expected],
                )

    def test_c_ocr_ink_multiline_matches_reference_crops_and_result(self):
        """I2/I4: Multi-line region with ocrInk produces identical crops, original, ocrAlternatives, and skippedRegions."""
        image = Image.new('RGB', (200, 200), 'white')
        # Paint #b400f0 (180, 0, 240) at distinct positions in l1, l2, and l3; leave l4 white.
        image.paste((180, 0, 240), (15, 20, 30, 40))
        image.paste((180, 0, 240), (75, 100, 90, 120))
        image.paste((180, 0, 240), (130, 20, 145, 40))

        l1 = [[50, 50], [250, 50], [250, 950], [50, 950]]
        l2 = [[300, 50], [500, 50], [500, 950], [300, 950]]
        l3 = [[620, 50], [780, 50], [780, 950], [620, 950]]
        l4 = [[820, 50], [980, 50], [980, 950], [820, 950]]
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 600, 1000],
                'ocrInk': '#b400f0',
                'textLines': [{'id': 'l1', 'polygon': l1}, {'id': 'l2', 'polygon': l2}],
            },
            {
                'id': 'r2',
                'box': [600, 0, 400, 1000],
                'ocrInk': '#b400f0',
                'textLines': [{'id': 'l3', 'polygon': l3}, {'id': 'l4', 'polygon': l4}],
            },
        ]

        expected_crops = [
            normalize_ink(_reference_line_crop(image, l1), '#b400f0'),
            normalize_ink(_reference_line_crop(image, l2), '#b400f0'),
            normalize_ink(image.crop(_reference_box_pixels(image, regions[0]['box'])), '#b400f0'),
        ]
        received = []
        answers = iter(['一行目', '二行目', '全体'])

        def fake_ocr(crop):
            received.append((crop.mode, crop.size, crop.tobytes()))
            return next(answers)

        result = recognize_regions(image, regions, fake_ocr)
        self.assertEqual(
            received,
            [(c.mode, c.size, c.tobytes()) for c in expected_crops],
        )
        self.assertEqual(
            result,
            {
                'regions': [{'id': 'r1', 'original': '全体', 'ocrAlternatives': ['一行目\n二行目']}],
                'skippedRegions': ['r2'],
            },
        )

    def test_d_page_array_is_released_before_model_runs(self):
        """Large page array (~27 MB) is not kept alive during OCR model execution (regression guard)."""
        width, height = 3000, 3000
        page_bytes = width * height * 3
        image = Image.new('RGB', (width, height), 'white')
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 100, 100],
                'textLines': [
                    {'id': 'l1', 'polygon': [[10, 10], [20, 10], [20, 20], [10, 20]]},
                    {'id': 'l2', 'polygon': [[30, 10], [40, 10], [40, 20], [30, 20]]},
                ],
            }
        ]

        was_tracing = tracemalloc.is_tracing()
        if not was_tracing:
            tracemalloc.start()
            self.addCleanup(tracemalloc.stop)

        gc.collect()
        before = tracemalloc.get_traced_memory()[0]
        deltas = []

        def fake_ocr(crop):
            gc.collect()
            deltas.append(tracemalloc.get_traced_memory()[0] - before)
            return '検証'

        recognize_regions(image, regions, fake_ocr)
        self.assertTrue(deltas)
        self.assertLess(max(deltas), page_bytes // 2)

    def test_e_page_source_array_is_readonly_and_cached(self):
        """PageSource(image).array is read-only (assignment raises ValueError) and cached."""
        from line_crops import PageSource

        image = _make_textured_image('RGB', width=40, height=40, seed=3)
        source = PageSource(image)
        arr = source.array
        self.assertFalse(arr.flags.writeable)
        with self.assertRaises(ValueError):
            arr[0, 0, 0] = 0
        self.assertIs(source.array, arr)

    def test_f_page_source_crop_and_line_size_match_reference_and_reject_tiny(self):
        """crop_text_line and line_size with PageSource match reference; tiny line raises UnreadableCrop."""
        import numpy as np
        from line_crops import PageSource, UnreadableCrop, crop_text_line, line_size

        image = _make_textured_image('RGB', width=200, height=160, seed=5)
        source = PageSource(image)
        polygon = [[100, 150], [420, 120], [460, 720], [130, 760]]

        expected_points = np.asarray(
            [[p[0] / 1000 * image.width, p[1] / 1000 * image.height] for p in polygon],
            dtype=np.float32,
        )
        expected_width = round(
            max(float(np.linalg.norm(expected_points[1] - expected_points[0])),
                float(np.linalg.norm(expected_points[2] - expected_points[3])))
        )
        expected_height = round(
            max(float(np.linalg.norm(expected_points[3] - expected_points[0])),
                float(np.linalg.norm(expected_points[2] - expected_points[1])))
        )

        points, width, height = line_size(source, polygon)
        self.assertTrue(np.array_equal(points, expected_points))
        self.assertEqual((width, height), (expected_width, expected_height))

        crop = crop_text_line(source, polygon)
        expected_crop = _reference_line_crop(image, polygon)
        self.assertEqual((crop.mode, crop.size, crop.tobytes()),
                         (expected_crop.mode, expected_crop.size, expected_crop.tobytes()))

        tiny = [[100, 100], [104, 100], [104, 500], [100, 500]]
        with self.assertRaises(UnreadableCrop):
            line_size(source, tiny)
        with self.assertRaises(UnreadableCrop):
            crop_text_line(source, tiny)

    def test_g_page_array_weakrefs_dead_on_read_many_entry_with_ink_skip(self):
        """On entry to read_many (before any gc.collect), all warp source weakrefs are dead even after a partial ocrInk generator."""
        refs = _track_warp_sources(self)
        image = Image.new('RGB', (200, 200), 'white')
        # Paint #b400f0 (180, 0, 240) in l3 and l5 of r2; leave l4 white so Batch.plan stops at l4 without cropping l5.
        image.paste((180, 0, 240), (115, 20, 135, 40))
        image.paste((180, 0, 240), (176, 20, 192, 40))

        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'textLines': [
                    {'id': 'l1', 'polygon': [[50, 50], [200, 50], [200, 950], [50, 950]]},
                    {'id': 'l2', 'polygon': [[250, 50], [450, 50], [450, 950], [250, 950]]},
                ],
            },
            {
                'id': 'r2',
                'box': [500, 0, 500, 1000],
                'ocrInk': '#b400f0',
                'textLines': [
                    {'id': 'l3', 'polygon': [[550, 50], [700, 50], [700, 950], [550, 950]]},
                    {'id': 'l4', 'polygon': [[720, 50], [840, 50], [840, 950], [720, 950]]},
                    {'id': 'l5', 'polygon': [[860, 50], [980, 50], [980, 950], [860, 950]]},
                ],
            },
        ]

        test = self

        class FakeBatchOcr:
            def read_many(self, crops):
                test.assertEqual(len(refs), 4)
                for ref in refs:
                    test.assertIsNone(ref())
                return [{'text': '検証'} for _ in crops]

        result = recognize_regions(image, regions, FakeBatchOcr())
        self.assertEqual(
            result,
            {
                'regions': [{'id': 'r1', 'original': '検証\n検証'}],
                'skippedRegions': ['r2'],
            },
        )

    def test_h_page_array_released_when_batch_planning_fails_after_cropping(self):
        """When batch planning raises after cropping lines, all warp source weakrefs are dead even while exception traceback is held."""
        refs = _track_warp_sources(self)
        image = _make_textured_image('RGB', width=200, height=160, seed=13)
        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'textLines': [
                    {'id': 'l1', 'polygon': [[50, 50], [200, 50], [200, 950], [50, 950]]},
                    {'id': 'l2', 'polygon': [[250, 50], [450, 50], [450, 950], [250, 950]]},
                ],
            },
            # Duplicate region ID fails after r1 has already cropped its lines.
            {'id': 'r1', 'box': [500, 0, 500, 1000]},
        ]

        caught = None
        try:
            recognize_regions(image, regions, lambda crop: '検証')
        except ValueError as error:
            caught = error

        self.assertIsNotNone(caught)
        self.assertIn('Mã vùng không hợp lệ.', str(caught))
        self.assertIsNotNone(caught.__traceback__)
        self.assertTrue(refs)
        for ref in refs:
            self.assertIsNone(ref())
        del caught

    def test_i_page_source_context_manager_releases_array_on_exit(self):
        """PageSource works as a context manager and drops its array on __exit__."""
        from line_crops import PageSource

        image = _make_textured_image('RGB', width=40, height=40, seed=17)
        with PageSource(image) as source:
            arr = source.array
            self.assertEqual(arr.shape, (40, 40, 3))
            self.assertFalse(arr.flags.writeable)
            arr_ref = weakref.ref(arr)
            del arr
            self.assertIsNotNone(arr_ref())

        self.assertIsNone(arr_ref())


if __name__ == '__main__':
    unittest.main()
