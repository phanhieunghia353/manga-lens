"""Fetch the pinned LaMa weights that scripts/export-lama-onnx.py turns into the
model the restorer runs. No images leave the machine."""
import json
from pathlib import Path
from prepare_translator import download

ROOT = Path(__file__).resolve().parents[1]

if __name__ == '__main__':
    folder = ROOT / '.runtime/restorer-source'
    folder.mkdir(parents=True, exist_ok=True)
    source = json.loads((ROOT / 'reader/restorer-lock.json').read_text(encoding='utf-8'))['source']
    download(source['url'], folder / 'big-lama.pt', source['sha256'], source['bytes'])
