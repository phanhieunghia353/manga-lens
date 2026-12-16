"""Install pinned portable Windows runtime and GGUF; never executes model code."""
import hashlib
import json
import time
import urllib.request
import zipfile
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[1]
FOLDER = ROOT / '.runtime/translator'
PARALLEL_THRESHOLD = 1_000_000_000


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as source:
        while chunk := source.read(8 * 1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def download(url, path, expected, total):
    if path.is_file() and path.stat().st_size == total and sha256(path) == expected:
        print(f'{path.name}: verified cached file.', flush=True)
        return
    partial = path.with_suffix(path.suffix + '.partial')
    start = partial.stat().st_size if partial.exists() else 0
    if start == total and sha256(partial) == expected:
        partial.replace(path)
        return
    if start >= total:
        partial.write_bytes(b'')
        start = 0
    if total > PARALLEL_THRESHOLD and start < total:
        # Independent byte ranges; each response must exactly match its range.
        ranges = []
        size = (total - start + 3) // 4
        for index, offset in enumerate(range(start, total, size)):
            ranges.append((index, offset, min(total - 1, offset + size - 1)))
        def fetch_part(spec):
            index, first, last = spec
            piece = partial.with_suffix(f'.part-{first}-{last}')
            count = piece.stat().st_size if piece.exists() else 0
            required = last - first + 1
            if count > required:
                raise ValueError('Unexpected partial range size.')
            if count == required:
                return piece
            request = urllib.request.Request(
                url,
                headers={'User-Agent': 'Manga-Lens-local-translator', 'Range': f'bytes={first+count}-{last}'},
            )
            with urllib.request.urlopen(request, timeout=120) as response:
                if (
                    response.status != 206
                    or response.headers.get('Content-Range') != f'bytes {first+count}-{last}/{total}'
                ):
                    raise ValueError('Download server did not honor the requested byte range.')
                with piece.open('ab') as output:
                    while chunk := response.read(4 * 1024 * 1024):
                        count += len(chunk)
                        if count > required:
                            raise ValueError('Oversized byte range.')
                        output.write(chunk)
            if count != required:
                raise ValueError('Incomplete byte range; rerun setup to resume.')
            print(f'{path.name}: range {index+1}/{len(ranges)} complete.', flush=True)
            return piece
        with ThreadPoolExecutor(max_workers=4) as pool:
            futures = [pool.submit(fetch_part, spec) for spec in ranges]
            while not all(f.done() for f in futures):
                wait(futures, timeout=10)
                progress = start + sum(
                    p.stat().st_size
                    for _, first, last in ranges
                    if (p := partial.with_suffix(f'.part-{first}-{last}')).exists()
                )
                print(f'{path.name}: {progress/1e9:.2f}/{total/1e9:.2f} GB', flush=True)
            pieces = [f.result() for f in futures]
        assembled = path.with_suffix(path.suffix + '.assembled')
        with assembled.open('wb') as output:
            if partial.exists():
                with partial.open('rb') as source:
                    while chunk := source.read(8 * 1024 * 1024):
                        output.write(chunk)
            for piece in pieces:
                with piece.open('rb') as source:
                    while chunk := source.read(8 * 1024 * 1024):
                        output.write(chunk)
        if assembled.stat().st_size != total or sha256(assembled) != expected:
            raise ValueError('Combined model checksum mismatch; not activated.')
        assembled.replace(path)
        if partial.exists():
            partial.unlink()
        for piece in pieces:
            piece.unlink()
        print(f'{path.name}: SHA-256 verified.', flush=True)
        return
    request = urllib.request.Request(
        url,
        headers={'User-Agent': 'Manga-Lens-local-translator', **({'Range': f'bytes={start}-'} if start else {})},
    )
    with urllib.request.urlopen(request, timeout=120) as response:
        if response.status != 206:
            start = 0
        received = start
        last = time.monotonic()
        with partial.open('ab' if start else 'wb') as output:
            while chunk := response.read(4 * 1024 * 1024):
                output.write(chunk)
                received += len(chunk)
                if time.monotonic() - last > 15:
                    print(f'{path.name}: {received / 1e9:.2f}/{total / 1e9:.2f} GB', flush=True)
                    last = time.monotonic()
    if partial.stat().st_size != total or sha256(partial) != expected:
        raise ValueError(f'Size/checksum mismatch: {path.name}; not activated.')
    partial.replace(path)
    print(f'{path.name}: SHA-256 verified.', flush=True)


def main():
    FOLDER.mkdir(parents=True, exist_ok=True)
    lock = json.loads((ROOT / 'reader/translator-lock.json').read_text(encoding='utf-8'))
    runtime, model = lock['runtime'], lock['model']
    download(runtime['licenseUrl'], FOLDER / 'LICENSE-llama.cpp', runtime['licenseSha256'], runtime['licenseBytes'])
    archive_path = FOLDER / 'llama-vulkan.zip'
    download(runtime['url'], archive_path, runtime['sha256'], runtime['bytes'])
    runtime_path = FOLDER / 'llama'
    with zipfile.ZipFile(archive_path) as archive:
        for item in archive.infolist():
            parts = PurePosixPath(item.filename).parts
            if not parts or '..' in parts or PurePosixPath(item.filename).is_absolute():
                raise ValueError('Unsafe runtime archive path.')
            target = runtime_path.joinpath(*parts)
            if not target.resolve().is_relative_to(runtime_path.resolve()):
                raise ValueError('Runtime archive escaped target.')
            if item.is_dir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                data = archive.read(item)
                if target.is_file() and sha256(target) == hashlib.sha256(data).hexdigest():
                    continue
                target.write_bytes(data)
    model_path = FOLDER / model['file']
    url = f'https://huggingface.co/{model["repository"]}/resolve/{model["revision"]}/{model["file"]}'
    download(url, model_path, model['sha256'], model['bytes'])
    servers = list(runtime_path.rglob('llama-server.exe'))
    if len(servers) != 1:
        raise ValueError('Expected exactly one portable llama-server.exe.')
    manifest = {**lock, 'serverPath': str(servers[0]), 'modelPath': str(model_path)}
    (FOLDER / 'manifest.json').write_text(json.dumps(manifest, indent=2), encoding='utf-8')
    print('Portable local translator ready. No system installation or remote API account.', flush=True)


if __name__ == '__main__':
    main()
