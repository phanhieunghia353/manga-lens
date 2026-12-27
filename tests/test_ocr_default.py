"""Default OCR catalog selection contract."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'reader'))
from ocr_catalog import selection


class OcrDefaultTests(unittest.TestCase):
    def test_missing_selection_file_defaults_to_nar_on_auto(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(
                selection(root),
                {'schemaVersion': 1, 'model': 'nar-r16', 'device': 'auto'},
            )

    def test_existing_manga_ocr_selection_is_returned_unchanged(self):
        with tempfile.TemporaryDirectory() as root:
            ocr_dir = Path(root) / '.runtime/ocr'
            ocr_dir.mkdir(parents=True)
            saved = {'schemaVersion': 1, 'model': 'manga-ocr', 'device': 'auto'}
            (ocr_dir / 'selection.json').write_text(json.dumps(saved), encoding='utf-8')
            self.assertEqual(selection(root), saved)


if __name__ == '__main__':
    unittest.main()
