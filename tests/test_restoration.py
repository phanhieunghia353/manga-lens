import sys,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
import numpy as np
from restorer import removal_mask
from text_style import style_blocks,normalize_ink
from PIL import Image


class RestorationTests(unittest.TestCase):
    def test_mask_never_uses_entire_display_rectangle(self):
        probability=np.zeros((100,160),np.uint8);probability[20:40,20:25]=255;probability[50:70,130:140]=255
        regions=[{'box':[0,0,1000,1000],'textLines':[{'polygon':[[100,100],[200,100],[200,450],[100,450]]}]}]
        mask=removal_mask((160,100),probability,regions)
        self.assertTrue(mask[30,22]>0);self.assertEqual(mask[60,135],0);self.assertEqual(mask[85,80],0)
        self.assertLess((mask>0).sum(),160*100*.1)

    def test_two_multiline_color_runs_are_separate_but_emphasis_is_not(self):
        rgb=np.full((120,160,3),255,np.uint8);probability=np.zeros((120,160),np.uint8);lines=[]
        for i,color in enumerate([(180,0,240),(180,0,240),(0,210,140),(0,210,140)]):
            x=10+i*35;rgb[10:100,x:x+15]=color;probability[10:100,x:x+15]=255
            lines.append([[x,10],[x+15,10],[x+15,100],[x,100]])
        blocks=[{'xyxy':[0,0,160,120],'lines':lines,'vertical':True}]
        split=style_blocks(blocks,rgb,probability)
        self.assertEqual([len(b['lines']) for b in split],[2,2]);self.assertNotEqual(split[0]['inkColor'],split[1]['inkColor'])
        blocks[0]['lines']=lines[1:];self.assertEqual(len(style_blocks(blocks,rgb,probability)),1)

    def test_normalized_colored_ink_preserves_glyph_and_removes_background(self):
        pixels=np.full((40,30,3),[100,140,150],np.uint8);pixels[5:30,10:14]=[180,0,240]
        crop=normalize_ink(Image.fromarray(pixels),'#b400f0')
        self.assertEqual(crop.getpixel((11,12)),(0,0,0));self.assertEqual(crop.getpixel((2,2)),(255,255,255))



class _StubTensor:
    def __init__(self, array):
        self._array = array

    def float(self):
        return _StubTensor(self._array.astype(np.float32))

    def unsqueeze(self, dim):
        return _StubTensor(np.expand_dims(self._array, axis=dim))

    def __truediv__(self, value):
        return _StubTensor(self._array / value)

    def __getitem__(self, item):
        return _StubTensor(self._array[item])

    def permute(self, *axes):
        return _StubTensor(np.transpose(self._array, axes))

    def numpy(self):
        return self._array


class RestorationSkippedRegionTests(unittest.TestCase):
    def test_omitted_skipped_region_is_unmasked_and_patch_alpha_zero(self):
        import base64
        import contextlib
        import io
        import threading
        from types import SimpleNamespace
        from restorer import Restorer

        image = Image.new('RGB', (160, 100), 'white')
        probability = np.zeros((100, 160), np.uint8)
        probability[20:40, 10:30] = 255
        probability[20:40, 45:65] = 255
        r2 = {
            'id': 'r2',
            'box': [281.25, 200, 125, 200],
            'textLines': [{'id': 'l2', 'polygon': [[281.25, 200], [406.25, 200], [406.25, 400], [281.25, 400]]}],
        }

        mask = removal_mask((160, 100), probability, [r2])
        self.assertEqual(int(mask[20:40, 10:30].sum()), 0)
        self.assertGreater(int(mask[20:40, 45:65].sum()), 0)

        restorer = Restorer.__new__(Restorer)
        restorer.lock = threading.Lock()
        restorer.revision = 'stub'
        restorer.torch = SimpleNamespace(
            inference_mode=contextlib.nullcontext,
            from_numpy=lambda arr: _StubTensor(arr),
        )
        restorer.model = lambda a, b: a

        result = restorer.restore(image, probability, [r2])
        self.assertTrue(result['patches'])
        alpha_grid = np.zeros((100, 160), np.uint8)
        for patch in result['patches']:
            _, b64 = patch['image'].split(',', 1)
            rgba = np.asarray(Image.open(io.BytesIO(base64.b64decode(b64))).convert('RGBA'))
            bx, by, bw, bh = patch['box']
            x0 = round(bx / 1000 * 160)
            y0 = round(by / 1000 * 100)
            x1 = min(160, x0 + rgba.shape[1])
            y1 = min(100, y0 + rgba.shape[0])
            alpha_grid[y0:y1, x0:x1] = np.maximum(alpha_grid[y0:y1, x0:x1], rgba[: y1 - y0, : x1 - x0, 3])

        self.assertTrue((alpha_grid[20:40, 10:30] == 0).all())


class KeptRegionTests(unittest.TestCase):
    """A region OCR could not read is left as it is: nothing of it is erased,
    even where the widened mask of a neighbouring line reaches it."""
    # 160 x 100 page. r1 (skipped) covers pixels x 28..44, its ink reaching x 43;
    # r2 (erased) covers x 45..65. r2's brush is 4 px, so its mask reaches into r1.
    SKIPPED = {'id': 'r1', 'box': [175, 200, 100, 200],
               'textLines': [{'id': 'l1', 'polygon': [[175, 200], [275, 200], [275, 400], [175, 400]]}]}
    ERASED = {'id': 'r2', 'box': [281.25, 200, 125, 200],
              'textLines': [{'id': 'l2', 'polygon': [[281.25, 200], [406.25, 200], [406.25, 400], [281.25, 400]]}]}

    def probability(self):
        probability = np.zeros((100, 160), np.uint8)
        probability[20:40, 30:44] = 255
        probability[20:40, 45:65] = 255
        return probability

    def test_a_neighbouring_line_reaches_the_skipped_text_without_keep(self):
        # The case keepRegions exists for.
        mask = removal_mask((160, 100), self.probability(), [self.ERASED])
        self.assertGreater(int(mask[20:40, 30:44].sum()), 0)

    def test_nothing_of_a_kept_region_is_erased_and_its_neighbour_still_is(self):
        mask = removal_mask((160, 100), self.probability(), [self.ERASED], [self.SKIPPED])
        self.assertEqual(int(mask[15:45, 25:45].sum()), 0)
        self.assertGreater(int(mask[20:40, 50:65].sum()), 0)

    def test_a_kept_region_without_lines_keeps_its_box(self):
        box_only = {'id': 'r1', 'box': self.SKIPPED['box']}
        mask = removal_mask((160, 100), self.probability(), [self.ERASED], [box_only])
        self.assertEqual(int(mask[20:40, 28:44].sum()), 0)
        self.assertGreater(int(mask[20:40, 50:65].sum()), 0)

    def test_restore_passes_the_regions_to_keep_to_the_mask(self):
        import contextlib
        import threading
        from types import SimpleNamespace
        from restorer import Restorer
        restorer = Restorer.__new__(Restorer)
        restorer.lock = threading.Lock()
        restorer.revision = 'stub'
        restorer.torch = SimpleNamespace(inference_mode=contextlib.nullcontext, from_numpy=lambda arr: _StubTensor(arr))
        restorer.model = lambda a, b: a
        image = Image.new('RGB', (160, 100), 'white')
        kept = restorer.restore(image, self.probability(), [self.ERASED], [self.SKIPPED])
        erased = restorer.restore(image, self.probability(), [self.ERASED])
        self.assertLess(kept['maskedPixels'], erased['maskedPixels'])
        self.assertEqual(kept['maskedPixels'], int((removal_mask((160, 100), self.probability(), [self.ERASED], [self.SKIPPED]) > 0).sum()))

    def test_the_request_names_valid_regions_to_keep_or_is_refused(self):
        from restorer import restoration_regions
        erased = [self.ERASED]
        self.assertEqual(restoration_regions({'regions': erased}), (erased, []))
        self.assertEqual(restoration_regions({'regions': erased, 'keepRegions': [self.SKIPPED]}), (erased, [self.SKIPPED]))
        box_only = {'id': 'r1', 'box': [0, 0, 10, 10]}
        self.assertEqual(restoration_regions({'regions': erased, 'keepRegions': [box_only]}), (erased, [box_only]))
        bad_line = {'id': 'r1', 'box': [0, 0, 10, 10], 'textLines': [{'id': 'l', 'polygon': [[0, 0], [500, 0], [500, 5], [0, 5]]}]}
        for keep in ('r1', None, {'id': 'r1'}, ['r1'], [{'id': 'r1'}], [{'id': 'r1', 'box': [0, 0, 0, 10]}],
                     [{'id': 'r1', 'box': [990, 0, 20, 10]}], [bad_line], [box_only] * 301):
            with self.subTest(keep=str(keep)[:60]), self.assertRaises(ValueError):
                restoration_regions({'regions': erased, 'keepRegions': keep})
        for regions in (None, ['r2'], [{'id': 'r2', 'box': [0, 0, 10, 10]}]):
            with self.subTest(regions=regions), self.assertRaises(ValueError):
                restoration_regions({'regions': regions})


class KeptRegionLimitTests(unittest.TestCase):
    """What the restorer does when the text it keeps covers everything, and the
    request limits it shares with the engine."""
    SKIPPED = KeptRegionTests.SKIPPED
    # An erased region whose only line lies inside the skipped region's line.
    INSIDE = {'id': 'r2', 'box': [180, 210, 80, 150],
              'textLines': [{'id': 'l2', 'polygon': [[180, 210], [260, 210], [260, 360], [180, 360]]}]}

    def restorer(self):
        import contextlib
        import threading
        from types import SimpleNamespace
        from restorer import Restorer
        restorer = Restorer.__new__(Restorer)
        restorer.lock = threading.Lock()
        restorer.revision = 'stub'
        restorer.torch = SimpleNamespace(inference_mode=contextlib.nullcontext, from_numpy=lambda arr: _StubTensor(arr))
        restorer.model = lambda a, b: a
        return restorer

    def test_kept_text_covering_every_line_to_erase_restores_nothing_without_failing(self):
        probability = KeptRegionTests.probability(None)
        image = Image.new('RGB', (160, 100), 'white')
        result = self.restorer().restore(image, probability, [self.INSIDE], [self.SKIPPED])
        self.assertEqual(result['patches'], [])
        self.assertEqual(result['maskedPixels'], 0)
        self.assertEqual(result['imagePixels'], 160 * 100)

    def test_a_page_without_ink_to_erase_is_still_an_error(self):
        image = Image.new('RGB', (160, 100), 'white')
        empty = np.zeros((100, 160), np.uint8)
        with self.assertRaises(ValueError):
            self.restorer().restore(image, empty, [self.INSIDE], [self.SKIPPED])
        with self.assertRaises(ValueError):
            self.restorer().restore(image, empty, [self.INSIDE])

    def test_the_request_limits_are_the_engines(self):
        from restorer import restoration_regions
        erased = {'id': 'r', 'box': [0, 0, 10, 10], 'textLines': [{'id': 'l', 'polygon': [[0, 0], [10, 0], [10, 10], [0, 10]]}]}
        box_only = {'id': 'k', 'box': [0, 0, 10, 10]}
        self.assertEqual(len(restoration_regions({'regions': [erased] * 150, 'keepRegions': [box_only] * 150})[0]), 150)
        many_lines = {'id': 'r', 'box': [0, 0, 10, 10], 'textLines': [{'id': f'l{i}', 'polygon': [[0, 0], [10, 0], [10, 10], [0, 10]]} for i in range(100)]}
        self.assertEqual(len(restoration_regions({'regions': [many_lines] * 10, 'keepRegions': [many_lines] * 10})[0]), 10)
        bad_line = {'id': 'r', 'box': [0, 0, 10, 10], 'textLines': ['l']}
        for data in ({'regions': [erased] * 151, 'keepRegions': [box_only] * 150},
                     {'regions': [many_lines] * 11, 'keepRegions': [many_lines] * 10},
                     {'regions': [bad_line]}, {'regions': [erased], 'keepRegions': [bad_line]},
                     {'regions': [erased], 'keepRegions': None}):
            with self.subTest(data=str(data)[:80]), self.assertRaises(ValueError):
                restoration_regions(data)


class RestorerPinningTests(unittest.TestCase):
    """Restorer accepts only the restorer-lock.json pinned file and refuses custom hashes."""

    def test_pinned_restorer_accepted_and_custom_manifest_hash_refused(self):
        import hashlib
        import json
        import tempfile
        import types
        from unittest import mock
        import asset_paths
        import restorer

        pinned_bytes = b'pinned-lama-model'
        other_bytes = b'custom-lama-model'
        lock = {
            'model': 'LaMa big',
            'sha256': hashlib.sha256(pinned_bytes).hexdigest(),
            'bytes': len(pinned_bytes),
            'revision': 'lama-mask-v2-adaptive',
        }
        fake_torch = types.ModuleType('torch')
        fake_torch.set_num_threads = mock.MagicMock()
        fake_torch.jit = types.SimpleNamespace(
            load=mock.MagicMock(return_value=types.SimpleNamespace(eval=lambda: 'fake-model'))
        )

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'reader').mkdir()
            (root / 'reader/restorer-lock.json').write_text(json.dumps(lock), encoding='utf-8')
            model_path = root / '.runtime/restorer/big-lama.pt'
            model_path.parent.mkdir(parents=True)
            model_path.write_bytes(pinned_bytes)

            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch}),
                mock.patch.object(restorer, 'ROOT', root),
                mock.patch.object(asset_paths, 'ROOT', root),
                mock.patch.object(restorer, 'restorer_path', return_value=model_path),
                mock.patch.object(asset_paths, 'restorer_path', return_value=model_path),
                mock.patch.object(asset_paths, 'references', return_value=None),
            ):
                instance = restorer.Restorer()
                self.assertEqual(instance.revision, lock['revision'])

            model_path.write_bytes(other_bytes)
            assets = {
                'schemaVersion': 1,
                'restorerPath': str(model_path),
                'files': [{
                    'role': 'restorer',
                    'bytes': len(other_bytes),
                    'sha256': hashlib.sha256(other_bytes).hexdigest(),
                }],
            }
            with (
                mock.patch.dict(sys.modules, {'torch': fake_torch}),
                mock.patch.object(restorer, 'ROOT', root),
                mock.patch.object(asset_paths, 'ROOT', root),
                mock.patch.object(restorer, 'restorer_path', return_value=model_path),
                mock.patch.object(asset_paths, 'restorer_path', return_value=model_path),
                mock.patch.object(asset_paths, 'references', return_value=assets),
            ):
                with self.assertRaises(ValueError):
                    restorer.Restorer()


if __name__=='__main__':unittest.main()
