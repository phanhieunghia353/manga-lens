import sys,unittest,unittest.mock
from pathlib import Path
from PIL import Image
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
from ocr_jobs import recognize_regions

class OCRJobsTests(unittest.TestCase):
    def test_repeated_legacy_request_reads_pixels_again(self):
        from service import Reader
        import threading
        from types import SimpleNamespace
        calls=[]
        # recognize() reads the OCR info inside its lock; a legacy reader reports its own.
        reader=SimpleNamespace(lock=threading.Lock(),ocr=lambda crop:calls.append(crop.size) or '文字',ocr_info=lambda:{'execution':{'backend':'pytorch','device':'cpu'},'fallbackReason':None})
        image=Image.new('RGB',(30,30),'white');regions=[{'id':'a','box':[0,0,1000,1000]}]
        first=Reader.recognize(reader,image,regions);second=Reader.recognize(reader,image,regions)
        self.assertEqual(first,second);self.assertEqual(len(calls),2)
    def test_one_atomic_batch_preserves_region_ids_and_order(self):
        image=Image.new('RGB',(100,100),'white');image.paste('black',(50,0,100,100));calls=[]
        class Model:
            def read_many(self,images):calls.append(len(images));return [{'text':'白'},{'text':'黒'}]
        result=recognize_regions(image,[{'id':'right','box':[0,0,500,1000]},{'id':'left','box':[500,0,500,1000]}],Model())
        self.assertEqual(calls,[2]);self.assertEqual(result['regions'],[{'id':'right','original':'白'},{'id':'left','original':'黒'}])
    def test_result_count_mismatch_rejects_whole_page(self):
        class Model:
            def read_many(self,images):return []
        with self.assertRaisesRegex(ValueError,'thiếu hoặc thừa'):recognize_regions(Image.new('RGB',(30,30)),[{'id':'a','box':[0,0,1000,1000]}],Model())
    def test_duplicate_region_is_rejected_before_model_runs(self):
        class Model:
            def read_many(self,images):raise AssertionError('Invalid page reached inference')
        r={'id':'a','box':[0,0,1000,1000]}
        with self.assertRaises(ValueError):recognize_regions(Image.new('RGB',(30,30)),[r,r],Model())

class OCRJobsPartialSkipTests(unittest.TestCase):
    def test_1a_plain_partial_skip_returns_readable_region_and_skipped_id(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))

        class Model:
            def read_many(self, images):
                return [{'text': ''}, {'text': 'Xin chào'}]

        regions = [{'id': 'r1', 'box': [0, 0, 500, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': 'Xin chào'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1b_normalize_ink_failure_skips_region_without_failing_page(self):
        image = Image.new('RGB', (100, 100), 'white')
        calls = []

        class Model:
            def read_many(self, images):
                calls.append(len(images))
                return [{'text': 'こんにちは'}]

        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'ocrInk': '#b400f0',
                'textLines': [
                    {'id': 'l1', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                    {'id': 'l2', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]},
                ],
            },
            {
                'id': 'r2',
                'box': [500, 0, 500, 1000],
                'textLines': [{'id': 'l3', 'polygon': [[500, 0], [900, 0], [900, 1000], [500, 1000]]}],
            },
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(calls, [1])
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': 'こんにちは'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1b_normalize_ink_failure_on_second_line_skips_whole_region(self):
        image = Image.new('RGB', (100, 100), 'white')
        # Paint >= 10 matching #b400f0 pixels inside l1 only; l2 stays plain white.
        image.paste((180, 0, 240), (2, 10, 12, 20))

        class Model:
            def read_many(self, images):
                return [{'text': 'OK'} for _ in images]

        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'ocrInk': '#b400f0',
                'textLines': [
                    {'id': 'l1', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                    {'id': 'l2', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]},
                ],
            },
            {
                'id': 'r2',
                'box': [500, 0, 500, 1000],
                'textLines': [{'id': 'l3', 'polygon': [[500, 0], [900, 0], [900, 1000], [500, 1000]]}],
            },
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': 'OK'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1c_all_regions_empty_still_raises_value_error(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))

        class Model:
            def read_many(self, images):
                return [{'text': ''}, {'text': '   \n\t'}]

        regions = [{'id': 'r1', 'box': [0, 0, 500, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}]
        with self.assertRaises(ValueError):
            recognize_regions(image, regions, Model())

    def test_1c_all_regions_fail_normalize_ink_raises_without_empty_batch(self):
        image = Image.new('RGB', (100, 100), 'white')
        calls = []

        class Model:
            def read_many(self, images):
                calls.append(len(images))
                if not images:
                    raise AssertionError('read_many called with empty batch')
                return []

        regions = [
            {'id': 'r1', 'box': [0, 0, 500, 1000], 'ocrInk': '#b400f0'},
            {'id': 'r2', 'box': [500, 0, 500, 1000], 'ocrInk': '#b400f0'},
        ]
        with self.assertRaises(ValueError):
            recognize_regions(image, regions, Model())
        self.assertEqual(calls, [])

    def test_1d_multiline_partial_empty_skips_whole_region(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste((128, 128, 128), (25, 0, 50, 100))
        image.paste('black', (50, 0, 100, 100))

        class Model:
            def read_many(self, images):
                return [{'text': 'あ'}, {'text': '   '}, {'text': 'い'}]

        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'textLines': [
                    {'id': 'l1', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                    {'id': 'l2', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]},
                ],
            },
            {
                'id': 'r2',
                'box': [500, 0, 500, 1000],
                'textLines': [{'id': 'l3', 'polygon': [[500, 0], [900, 0], [900, 1000], [500, 1000]]}],
            },
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': 'い'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1d_non_string_ocr_text_skips_region(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))

        class Model:
            def read_many(self, images):
                return [{'text': None}, {'text': 'OK'}]

        regions = [{'id': 'r1', 'box': [0, 0, 500, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': 'OK'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1d_deduplicated_identical_crops_skip_all_referencing_regions(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))
        calls = []

        class Model:
            def read_many(self, images):
                calls.append(len(images))
                return [{'text': ''}, {'text': '黒'}]

        regions = [
            {'id': 'r1', 'box': [0, 0, 500, 500]},
            {'id': 'r2', 'box': [0, 500, 500, 500]},
            {'id': 'r3', 'box': [500, 0, 500, 1000]},
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(calls, [2])
        self.assertEqual(result['regions'], [{'id': 'r3', 'original': '黒'}])
        self.assertEqual(result['skippedRegions'], ['r1', 'r2'])

    def test_1d_order_preserved_when_middle_region_is_skipped(self):
        image = Image.new('RGB', (30, 100), 'white')
        image.paste((128, 128, 128), (10, 0, 20, 100))
        image.paste('black', (20, 0, 30, 100))

        class Model:
            def read_many(self, images):
                return [{'text': '一'}, {'text': ''}, {'text': '三'}]

        regions = [
            {'id': 'r1', 'box': [0, 0, 333, 1000]},
            {'id': 'r2', 'box': [333, 0, 334, 1000]},
            {'id': 'r3', 'box': [667, 0, 333, 1000]},
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r1', 'original': '一'}, {'id': 'r3', 'original': '三'}])
        self.assertEqual(result['skippedRegions'], ['r2'])

    def test_1d_legacy_callable_ocr_skips_empty_region(self):
        image = Image.new('RGB', (100, 100), 'white')
        image.paste('black', (50, 0, 100, 100))
        ocr = lambda crop: '' if crop.getpixel((0, 0)) == (255, 255, 255) else '文字'
        regions = [{'id': 'r1', 'box': [0, 0, 500, 1000]}, {'id': 'r2', 'box': [500, 0, 500, 1000]}]
        result = recognize_regions(image, regions, ocr)
        self.assertEqual(result['regions'], [{'id': 'r2', 'original': '文字'}])
        self.assertEqual(result['skippedRegions'], ['r1'])

    def test_1d_whole_crop_empty_does_not_skip_region_with_readable_lines(self):
        image = Image.new('RGB', (100, 100), 'white')
        # Different ink positions, so the two line crops are not deduplicated into one job.
        image.paste((180, 0, 240), (2, 10, 12, 20))
        image.paste((180, 0, 240), (27, 40, 37, 50))

        class Model:
            def read_many(self, images):
                return [{'text': 'A'}, {'text': 'B'}, {'text': ''}]

        regions = [
            {
                'id': 'r1',
                'box': [0, 0, 500, 1000],
                'ocrInk': '#b400f0',
                'textLines': [
                    {'id': 'l1', 'polygon': [[0, 0], [200, 0], [200, 1000], [0, 1000]]},
                    {'id': 'l2', 'polygon': [[250, 0], [450, 0], [450, 1000], [250, 1000]]},
                ],
            }
        ]
        result = recognize_regions(image, regions, Model())
        self.assertEqual(result['regions'], [{'id': 'r1', 'original': 'A\nB'}])
        self.assertEqual(result.get('skippedRegions', []), [])

    def test_a_malformed_ink_color_fails_the_page_instead_of_being_skipped(self):
        # Only "too little of this ink" skips a region; a broken color from the
        # detector is a bug to report, not an unreadable region.
        image = Image.new('RGB', (100, 100), 'white')
        image.paste((180, 0, 240), (2, 10, 12, 20))

        class Model:
            def read_many(self, images):
                raise AssertionError('a malformed page reached inference')

        regions = [{'id': 'r1', 'box': [0, 0, 500, 1000], 'ocrInk': '#zzzzzz'}, {'id': 'r2', 'box': [500, 0, 500, 1000]}]
        from text_style import InkNotFound
        with self.assertRaises(ValueError) as caught:
            recognize_regions(image, regions, Model())
        self.assertNotIsInstance(caught.exception, InkNotFound)


class OCRJobsBudgetTests(unittest.TestCase):
    """Crops are made one at a time: a skipped region or a page over budget
    never holds every line's crop in memory at once."""
    def counting_crops(self):
        import ocr_jobs
        made=[];real=ocr_jobs.crop_text_line
        def crop(image,polygon):
            made.append(polygon);return real(image,polygon)
        patcher=unittest.mock.patch.object(ocr_jobs,'crop_text_line',crop);patcher.start();self.addCleanup(patcher.stop)
        return made

    def lines(self,count):
        return [{'id':f'l{i}','polygon':[[i*100,0],[i*100+90,0],[i*100+90,1000],[i*100,1000]]} for i in range(count)]

    def test_a_region_whose_first_line_lacks_its_ink_cuts_no_other_line(self):
        made=self.counting_crops()
        image=Image.new('RGB',(100,100),'white');image.paste('black',(95,0,100,100))
        class Model:
            def read_many(self,images):return [{'text':'OK'} for _ in images]
        regions=[{'id':'r1','box':[0,0,900,1000],'ocrInk':'#b400f0','textLines':self.lines(9)},
                 {'id':'r2','box':[900,0,100,1000],'textLines':[{'id':'x','polygon':[[900,0],[1000,0],[1000,1000],[900,1000]]}]}]
        result=recognize_regions(image,regions,Model())
        self.assertEqual(result['skippedRegions'],['r1'])
        self.assertEqual(len(made),2,'one line of r1, then r2')

    def test_the_page_budget_stops_cutting_at_the_crop_that_exceeds_it(self):
        import ocr_jobs
        made=self.counting_crops()
        image=Image.new('RGB',(100,100),'white')
        for i in range(9):image.paste((i*20,0,0),(i*10+1,0,i*10+9,100))
        class Model:
            def read_many(self,images):raise AssertionError('a page over budget reached inference')
        # Each line crop is about 9 x 100 pixels: the second one passes the budget.
        with unittest.mock.patch.object(ocr_jobs,'MAX_PIXELS',1500):
            with self.assertRaisesRegex(ValueError,'Quá nhiều vùng OCR'):
                recognize_regions(image,[{'id':'r1','box':[0,0,900,1000],'textLines':self.lines(9)}],Model())
        self.assertEqual(len(made),2)

    def test_text_the_engine_trims_to_nothing_is_not_readable(self):
        # U+FEFF is not whitespace to Python, but the engine trims it as JavaScript does.
        image=Image.new('RGB',(100,100),'white');image.paste('black',(50,0,100,100))
        class Model:
            def read_many(self,images):return [{'text':'﻿　'},{'text':'OK'}]
        result=recognize_regions(image,[{'id':'r1','box':[0,0,500,1000]},{'id':'r2','box':[500,0,500,1000]}],Model())
        self.assertEqual(result,{'regions':[{'id':'r2','original':'OK'}],'skippedRegions':['r1']})


if __name__=='__main__':unittest.main()
