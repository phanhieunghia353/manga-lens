import importlib.util,sys,threading,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
from line_crops import validate_text_lines

class LineValidationTests(unittest.TestCase):
    def test_invalid_parent_cannot_authorize_points_outside_the_image(self):
        with self.assertRaises(ValueError):validate_text_lines({'box':[-100,-100,2000,2000],'textLines':[{'id':'l1','polygon':[[0,0],[10,0],[10,10],[0,10]]}]})

@unittest.skipUnless(importlib.util.find_spec('cv2'),'CTD crop tests require setup-ctd dependencies')
class LineCropTests(unittest.TestCase):
    def setUp(self):
        import numpy as np
        from PIL import Image
        y,x=np.indices((100,200));self.image=Image.fromarray(np.stack([x,y,x*0],axis=-1).astype('uint8'))
        self.line={'id':'l1','polygon':[[50,100],[150,100],[150,900],[50,900]]}
        self.region={'id':'g1','box':[0,0,1000,1000],'textLines':[self.line]}

    def test_vertical_crop_keeps_direction_and_corner_pixels(self):
        from line_crops import PageSource, crop_text_line
        crop=crop_text_line(PageSource(self.image),self.line['polygon'])
        self.assertEqual(crop.size,(20,80));self.assertEqual(crop.getpixel((0,0)),(10,10,0));self.assertEqual(crop.getpixel((19,79)),(30,90,0))

    def reader(self,calls):
        from service import Reader
        reader=Reader.__new__(Reader);reader.lock=threading.Lock()
        def ocr(image):calls.append(image.size);return '検証'
        # recognize() reads the OCR info inside its lock; a plain OCR function reports its own.
        reader.ocr=ocr;reader.ocr_info=lambda:{'execution':{'backend':'pytorch','device':'cpu'},'fallbackReason':None};return reader

    def test_ocr_reads_owned_line_again_for_each_fresh_request(self):
        calls=[];reader=self.reader(calls)
        self.assertEqual(reader.recognize(self.image,[self.region])['regions'][0]['original'],'検証')
        reader.recognize(self.image,[self.region]);self.assertEqual(calls,[(20,80),(20,80)])

    def test_one_line_cannot_be_read_under_two_parent_ids(self):
        calls=[];reader=self.reader(calls)
        with self.assertRaises(ValueError):reader.recognize(self.image,[self.region,{**self.region,'id':'g2'}])
        self.assertEqual(len(calls),0)  # Invalid page is rejected before any inference.

if __name__=='__main__':unittest.main()
