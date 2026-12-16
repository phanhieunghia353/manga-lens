"""Read the app's atomic references; never download or execute selected files."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def references():
    file = ROOT / '.runtime/model-assets.json'
    if not file.exists():
        return None
    if file.stat().st_size > 200000:
        raise ValueError('Invalid model references.')
    value = json.loads(file.read_text(encoding='utf-8-sig'))
    if value.get('schemaVersion') != 1:
        raise ValueError('Unsupported model references.')
    return value


def restorer_path():
    value = references()
    return Path(value['restorerPath']) if value else ROOT / '.runtime/restorer/big-lama.pt'
