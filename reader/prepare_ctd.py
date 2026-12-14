"""Fetch pinned CTD code/ONNX into ignored runtime; preserve upstream license."""
import hashlib
import json
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[1]
folder = ROOT / '.runtime/ctd'
lock = json.loads((ROOT / 'reader/ctd-lock.json').read_text(encoding='utf-8'))


def fetch_verified(name, url, expected):
    path = folder / name
    if path.exists() and hashlib.sha256(path.read_bytes()).hexdigest() == expected:
        return path
    temporary = path.with_suffix(path.suffix + '.partial')
    request = urllib.request.Request(url, headers={'User-Agent': 'Manga-Lens-CTD-setup'})
    with urllib.request.urlopen(request, timeout=120) as response, temporary.open('wb') as output:
        while chunk := response.read(1024 * 1024):
            output.write(chunk)
    if hashlib.sha256(temporary.read_bytes()).hexdigest() != expected:
        raise ValueError(f'Checksum mismatch: {name}. Runtime was not activated.')
    temporary.replace(path)
    return path


def main():
    folder.mkdir(parents=True, exist_ok=True)
    source = fetch_verified('source.zip', lock['sourceUrl'], lock['sourceSha256'])
    model = fetch_verified('comictextdetector.onnx', lock['modelUrl'], lock['modelSha256'])
    vendor = folder / 'vendor'
    with zipfile.ZipFile(source) as archive:
        for item in archive.infolist():
            parts = PurePosixPath(item.filename).parts
            if not parts or '..' in parts or PurePosixPath(item.filename).is_absolute():
                raise ValueError('Unsafe archive path.')
            if len(parts) < 2:
                continue
            target = vendor.joinpath(*parts[1:])
            if not target.resolve().is_relative_to(vendor.resolve()):
                raise ValueError('Archive target outside runtime.')
            if item.is_dir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(archive.read(item))
    if not (vendor / 'LICENSE').is_file():
        raise ValueError('Upstream license missing.')
    manifest = {**lock, 'vendorPath': str(vendor), 'modelPath': str(model)}
    (folder / 'manifest.json').write_text(json.dumps(manifest, indent=2), encoding='utf-8')
    print('Pinned CTD ONNX and source ready; upstream GPL-3.0 LICENSE retained.')


if __name__ == '__main__':
    main()
