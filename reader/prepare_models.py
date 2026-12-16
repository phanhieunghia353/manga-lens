"""Download public model weights into this project's ignored runtime folder."""
import json
import os
import ssl
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / '.runtime' / 'model-cache'
os.environ['HF_HOME'] = str(CACHE)
os.environ['HF_HUB_DISABLE_TELEMETRY'] = '1'
os.environ['HF_HUB_DISABLE_XET'] = '1'
from huggingface_hub import snapshot_download, set_client_factory
import httpx
# Respect the OS trust roots; keep certificate verification enabled.
set_client_factory(lambda: httpx.Client(verify=ssl.create_default_context(), follow_redirects=True, timeout=60))

models = {}
for key, repo, revision, patterns in (
    (
        'detector',
        'ogkalu/comic-text-and-bubble-detector',
        '16e8a622f91fabc6b5b65c96d32d1183f8843546',
        ['*.json', '*.safetensors'],
    ),
    (
        'ocr',
        'kha-white/manga-ocr-base',
        'aa6573bd10b0d446cbf622e29c3e084914df9741',
        ['*.json', '*.txt', 'pytorch_model.bin'],
    ),
):
    print(f'Downloading {key}: {repo} @ {revision}', flush=True)
    local = snapshot_download(
        repo_id=repo,
        revision=revision,
        allow_patterns=patterns,
        cache_dir=str(CACHE),
        token=False,
        max_workers=2,
    )
    models[key] = {'repo': repo, 'revision': revision, 'path': str(local)}
    output = ROOT / '.runtime' / 'reader' / 'models.json'
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(models, indent=2), encoding='utf-8')
output = ROOT / '.runtime' / 'reader' / 'models.json'
output.parent.mkdir(parents=True, exist_ok=True)
output.write_text(json.dumps(models, indent=2), encoding='utf-8')
print(f'Model manifest ready: {output}', flush=True)
