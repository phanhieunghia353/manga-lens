import sys,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
from ctd_layout import build_layout
from line_crops import validate_text_lines

def rect(x,y,w,h):return [[x,y],[x+w,y],[x+w,y+h],[x,y+h]]
def block(box,lines):return {'xyxy':box,'lines':lines,'vertical':True}

class CTDLayoutTests(unittest.TestCase):
    def test_parent_and_lines_are_different_levels_with_one_owner(self):
        result=build_layout([block([0,0,300,500],[rect(10,10,30,400),rect(80,10,30,400)])],300,500)
        self.assertEqual(len(result['regions']),1)
        self.assertEqual(len(result['hierarchy']['lines']),2)
        self.assertEqual(len(result['regions'][0]['textLines']),2)
        self.assertEqual(result['regions'][0]['kind'],'text')

    def test_duplicate_line_has_one_owner_and_empty_group_is_removed(self):
        line=rect(100,100,20,200)
        result=build_layout([block([0,0,400,400],[line]),block([90,90,130,310],[line])],400,400)
        self.assertEqual(len(result['regions']),1)
        self.assertEqual(len(result['hierarchy']['lines']),1)

    def test_display_box_does_not_retain_unowned_line_area(self):
        a,b=rect(10,10,30,100),rect(200,10,30,100)
        result=build_layout([block([0,0,300,200],[a,b]),block([190,0,240,120],[b])],300,200)
        self.assertEqual(len(result['regions']),2)
        first,second=result['regions']
        self.assertLess(first['box'][0]+first['box'][2],second['box'][0])

    def test_line_validation_rejects_duplicate_owner_and_outside_polygon(self):
        value={'box':[0,0,1000,1000],'textLines':[{'id':'l1','polygon':rect(10,10,100,100)}]}
        self.assertEqual(len(validate_text_lines(value)),1)
        with self.assertRaises(ValueError):validate_text_lines({**value,'textLines':value['textLines']*2})
        with self.assertRaises(ValueError):validate_text_lines({**value,'textLines':[{'id':'l1','polygon':rect(990,10,100,100)}]})

    def test_empty_and_malformed_geometry(self):
        self.assertEqual(build_layout([],100,100)['regions'],[])
        with self.assertRaises(ValueError):build_layout([block([0,0,10,10],[[[0,0]]])],10,10)
        with self.assertRaises(ValueError):validate_text_lines({'box':[0,0,1000,1000],'textLines':[{'id':'l1','polygon':[[1,1]]*4}]})

if __name__=='__main__':unittest.main()
