"""Regression cases for region deduplication; no models or image data needed."""
import sys
import unittest
import json
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'reader'))
from regions import deduplicate, iou, group_vertical_columns, recognition_boxes, normalized_region


def region(box, score=0.9, kind='dialogue'):
    return {'pixels': list(box), 'score': score, 'kind': kind}


class RegionRegressionTests(unittest.TestCase):
    def edge_fixture(self):
        return json.loads((Path(__file__).parent/'fixtures/column-edge-overhang.json').read_text(encoding='utf-8'))

    def test_actual_column_edge_overhang_is_grouped_without_losing_the_glyph_edge(self):
        fixture=self.edge_fixture()
        self.assertEqual(len(fixture['candidates']),14)
        result=group_vertical_columns(fixture['candidates'],fixture['bubbles'])
        self.assertEqual(len(result),fixture['expectedCount'])
        groups=[r for r in result if r.get('ocr_parts')]
        self.assertEqual(len(groups),1)
        top=min(r['pixels'][1] for r in fixture['target'])
        self.assertLess(top,fixture['parent']['pixels'][1])
        self.assertEqual(groups[0]['pixels'][1],top)
        self.assertEqual(len(groups[0]['ocr_parts']),3)
        affected=[r['pixels'] for r in fixture['target']]
        for candidate in fixture['candidates']:
            if candidate['pixels'] not in affected:self.assertIn(candidate,result)

    def test_large_edge_overhang_is_not_assumed_to_belong_to_the_same_block(self):
        import copy
        fixture=self.edge_fixture();candidates=copy.deepcopy(fixture['target'])
        parent=max(candidates,key=lambda r:(r['pixels'][2]-r['pixels'][0])*(r['pixels'][3]-r['pixels'][1]))
        child=min(candidates,key=lambda r:r['pixels'][1])
        height=child['pixels'][3]-child['pixels'][1]
        child['pixels'][1]=parent['pixels'][1]-12
        child['pixels'][3]=child['pixels'][1]+height
        self.assertEqual(len(group_vertical_columns(candidates)),3)

    def test_actual_edge_geometry_grouping_is_scale_independent(self):
        fixture=self.edge_fixture()
        for factor in (.5,2,3):
            candidates=[{**r,'pixels':[v*factor for v in r['pixels']]} for r in fixture['candidates']]
            bubbles=[{**r,'pixels':[v*factor for v in r['pixels']]} for r in fixture['bubbles']]
            self.assertEqual(len(group_vertical_columns(candidates,bubbles)),fixture['expectedCount'])

    def note_candidates(self):
        # Approximate screenshot geometry, not claimed to be raw predictions.
        return [region([58,54,415,400],.90,'caption'),region([330,50,408,313],.95),region([249,98,328,370],.94)]

    def test_short_columns_are_one_display_block_with_full_ocr_partition(self):
        candidates=self.note_candidates()
        self.assertEqual(len(deduplicate(candidates)),3)
        grouped=group_vertical_columns(candidates)
        self.assertEqual(len(grouped),1)
        result=normalized_region(grouped[0],0,470,470)
        parts=recognition_boxes(result)
        self.assertEqual(len(parts),3)
        self.assertEqual(sum(p[2] for p in parts),result['box'][2])
        self.assertEqual(parts[0][0]+parts[0][2],result['box'][0]+result['box'][2])
        self.assertEqual(parts[-1][0],result['box'][0])
        self.assertEqual(result['direction'],'vertical')

    def test_distinct_bubbles_veto_column_grouping(self):
        bubbles=[region([325,30,420,330]),region([245,90,330,380])]
        self.assertEqual(len(group_vertical_columns(self.note_candidates(),bubbles)),3)

    def test_single_short_column_does_not_trigger_grouping(self):
        self.assertEqual(len(group_vertical_columns(self.note_candidates()[:2])),2)

    def test_large_gaps_and_weak_parent_do_not_trigger_grouping(self):
        values=self.note_candidates();values[0]['score']=.4
        self.assertEqual(len(group_vertical_columns(values)),3)
        values=[region([0,0,800,400]),region([20,50,90,350]),region([650,50,720,350])]
        self.assertEqual(len(group_vertical_columns(values)),3)

    def test_partition_rejects_gaps_overlaps_missing_text_and_wrong_order(self):
        value={'box':[100,100,300,400],'layout':'vertical-columns','ocrParts':[[300,100,100,400],[100,100,200,400]]}
        self.assertEqual(len(recognition_boxes(value)),2)
        invalid=[[[300,100,100,400],[100,100,190,400]],[[300,100,100,400],[100,100,210,400]],[[100,100,200,400],[300,100,100,400]],[[300,101,100,399],[100,100,200,400]]]
        for parts in invalid:
            with self.assertRaises(ValueError):recognition_boxes({**value,'ocrParts':parts})

    def test_normalized_partition_stays_complete_at_different_resolutions(self):
        grouped=group_vertical_columns(self.note_candidates())[0]
        for width,height in [(470,470),(940,940),(1920,1080)]:
            value=normalized_region(grouped,0,width,height)
            self.assertEqual(sum(p[2] for p in recognition_boxes(value)),value['box'][2])

    def test_real_model_candidates_keep_dialogue_blocks_and_remove_nested_fragments(self):
        fixture = json.loads((Path(__file__).parent / 'fixtures/detector-candidates.json').read_text(encoding='utf-8'))
        kept = deduplicate(fixture['candidates'])
        self.assertEqual(len(kept), 22)
        dialogue = [r for r in kept if r['kind'] == 'dialogue']
        self.assertEqual(len(dialogue), 10)
        for expected in fixture['legacyDialogue']:
            self.assertTrue(any(iou(expected, r['pixels']) > .8 for r in dialogue))

    def test_reported_nested_columns_keep_complete_block_even_if_score_lower(self):
        # Approximate pixel bounds from user screenshot; not raw model output.
        outer = region([349, 164, 568, 728], .90)
        column = region([446, 165, 554, 727], .97)
        self.assertLess(iou(outer['pixels'], column['pixels']), .5)
        for candidates in ([outer, column], [column, outer]):
            self.assertEqual(deduplicate(candidates), [outer])

    def test_horizontal_line_fragment_and_small_tile_edge_drift(self):
        outer = region([100, 100, 700, 260], .9)
        fragment = region([95, 100, 400, 260], .95)
        self.assertEqual(deduplicate([fragment, outer]), [outer])

    def test_nearby_bubbles_and_small_boundary_overlap_are_preserved(self):
        for right in ([325, 100, 540, 660], [300, 100, 520, 660]):
            left, other = region([100, 100, 320, 660]), region(right)
            self.assertEqual(len(deduplicate([left, other])), 2)

    def test_significant_text_outside_larger_box_is_not_discarded(self):
        outer = region([100, 100, 700, 260], .9)
        partial = region([70, 100, 400, 260], .95)
        self.assertEqual(len(deduplicate([outer, partial])), 2)

    def test_small_annotation_inside_large_box_is_not_assumed_duplicate(self):
        outer = region([0, 0, 500, 600])
        annotation = region([200, 200, 280, 270])
        self.assertEqual(len(deduplicate([outer, annotation])), 2)

    def test_separate_blocks_inside_oversized_detection_are_preserved(self):
        outer = region([0, 0, 800, 800])
        first, second = region([50, 50, 350, 350]), region([450, 450, 750, 750])
        self.assertEqual(len(deduplicate([outer, first, second])), 3)

    def test_weak_large_box_does_not_displace_strong_narrow_region(self):
        outer, narrow = region([0, 0, 200, 600], .4), region([0, 0, 70, 600], .95)
        self.assertEqual(len(deduplicate([outer, narrow])), 2)

    def test_different_text_kinds_do_not_trigger_containment_suppression(self):
        outer = region([0, 0, 200, 600], .9, 'caption')
        inner = region([0, 0, 70, 600], .9, 'dialogue')
        self.assertEqual(len(deduplicate([inner, outer])), 2)

    def test_identical_and_jittered_duplicate_detections_are_removed(self):
        first = region([10, 10, 210, 610], .97)
        second = region([12, 12, 212, 612], .90)
        self.assertEqual(deduplicate([second, first, dict(first)]), [first])

    def test_nested_chain_is_deterministic_and_does_not_modify_input(self):
        large = region([0, 0, 300, 600], .9)
        middle = region([40, 0, 240, 600], .95)
        small = region([60, 0, 160, 600], .97)
        import copy
        candidates = [small, middle, large]; before = copy.deepcopy(candidates)
        self.assertEqual(deduplicate(candidates), [large])
        self.assertEqual(candidates, before)
        self.assertEqual(deduplicate([]), [])


if __name__ == '__main__':
    unittest.main()
