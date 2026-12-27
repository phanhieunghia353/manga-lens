"""Stage the background payload of a Windows portable build.

Run with the bundled Python in isolated mode (-I -B), from
scripts/build-windows-release.ps1:

    # Default: from a verified earlier build (app/payload.json)
    python -I -B scripts/stage-payload.py --built <verified Manga-Lens-Local/app>
                                          --app <staged app> --repo <repository>

    # Legacy: from a verified background-payload delivery (app/desktop/background-payload.json)
    python -I -B scripts/stage-payload.py --source <legacy Manga-Lens-Local/app>
                                          --app <staged app> --repo <repository>
                                          --wheels <folder of the pinned wheels>

Two modes and trust chain: `--source` stages from a legacy delivery via its
SHA-256-pinned `desktop/background-payload.json` (installing pinned replacement
wheels and unpacking llama.cpp and CTD); `--built` stages from an earlier
verified build whose `app/payload.json` is pinned in `packaging/runtime-lock.json`
under `payload.built` (with the verified portable ZIP's SHA-256 recorded next to
it). Pinning its manifest keeps that exact chain of custody without
re-downloading.

In both modes only files listed in the pinned manifest are copied, each checked
for path safety, regular file type (never following links), byte size, and
SHA-256; anything else in the source folder (settings, logs, temp files) is
never read. The launchers in site-packages/bin are left out. In `--built` mode
`requirementsSha256` and `wheels` in the source manifest must also match the
current locks (a changed lock requires a new
verified build or `--source` mode). Then:
- every pin of the current reader/*-lock.json must match with the same hash
  (except `translator/llama-vulkan.zip` in `--built` mode, where llama-server
  is already unpacked and pinned by the build manifest, and we require exactly
  one `llama-server.exe` under `.runtime/translator/llama`);
- required libraries and the CTD GPL-3.0 LICENSE must be present;
- the libraries are imported from their new place by reader/check_dependencies.py;
- app/payload.json is rewritten from the staged files under app/.runtime.
"""
import argparse
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import zipfile
from pathlib import Path, PurePosixPath

REQUIRED_LIBRARIES = ['torch/__init__.py', 'torch/lib/torch_cpu.dll', 'manga_ocr/ocr.py', 'transformers/__init__.py', 'cv2/__init__.py', 'onnxruntime/__init__.py']
REQUIRED_COMPONENTS = ['detector', 'ocr', 'restorer']
SITE = '.runtime/reader-venv/Lib/site-packages/'
MAX_MANIFEST_BYTES = 32 * 1024 * 1024  # 32 MiB; the 21k-entry payload.json is ~5 MiB.
COPY_CHUNK_BYTES = 1024 * 1024


def is_link(path):
    """True for symbolic links and Windows directory junctions."""
    return path.is_symlink() or (hasattr(path, 'is_junction') and path.is_junction())


def require_real_dir(path, label):
    if is_link(path):
        raise ValueError(f'{label} must not be a symbolic link or junction: {path}')
    try:
        st = path.lstat()
    except FileNotFoundError as exc:
        raise ValueError(f'{label} does not exist: {path}') from exc
    if not stat.S_ISDIR(st.st_mode):
        raise ValueError(f'{label} is not a directory: {path}')


def read_regular_bytes(path, max_bytes, label):
    if is_link(path):
        raise ValueError(f'{label} must not be a symbolic link or junction: {path}')
    try:
        st = path.lstat()
    except FileNotFoundError as exc:
        raise ValueError(f'{label} is missing: {path}') from exc
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f'{label} must be a regular file: {path}')
    if st.st_size > max_bytes:
        raise ValueError(f'{label} exceeds size limit ({st.st_size} > {max_bytes} bytes): {path}')
    with path.open('rb') as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f'{label} must be a regular file: {path}')
        content = stream.read(max_bytes + 1)
    if len(content) > max_bytes:
        raise ValueError(f'{label} exceeds size limit ({max_bytes} bytes): {path}')
    return content


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def git_blob_sha1(content):
    return hashlib.sha1(b'blob ' + str(len(content)).encode() + b'\0' + content).hexdigest()


def pins(repo):
    """Path under .runtime -> (sha256 or None, git blob sha1 or None), from the current locks."""
    reader = repo / 'reader'
    load = lambda name: json.loads((reader / name).read_text('utf-8'))
    ctd, ocr, lama, llm = (load(name + '-lock.json') for name in ['ctd', 'ocr', 'restorer', 'translator'])
    result = {
        'ctd/comictextdetector.onnx': (ctd['modelSha256'], None),
        'ctd/source.zip': (ctd['sourceSha256'], None),
        'restorer/lama.onnx': (lama['sha256'], None),
        'translator/llama-vulkan.zip': (llm['runtime']['sha256'], None),
        'translator/LICENSE-llama.cpp': (llm['runtime']['licenseSha256'], None),
    }
    snapshot = 'model-cache/models--' + ocr['repo'].replace('/', '--') + '/snapshots/' + ocr['revision']
    for file in ocr['files']:
        result[snapshot + '/' + file['name']] = (file.get('sha256'), file.get('gitSha1'))
    for model, entry in load('ocr-catalog-lock.json')['models'].items():
        for name, record in entry['files'].items():
            result['ocr-models/' + model + '/' + name] = (record['sha256'], None)
    for model, entry in load('detector-catalog-lock.json')['models'].items():
        for name, record in entry.get('files', {}).items():
            result['detector-models/' + model + '/' + name] = (record['sha256'], None)
    return result


def safe_parts(name):
    parts = PurePosixPath(name).parts
    if not parts or '..' in parts or PurePosixPath(name).is_absolute() or ':' in name or '\\' in name:
        raise ValueError('Unsafe archive entry: ' + name)
    return parts


def unpack(archive_path, target, strip):
    """Extracts `archive_path` into `target`, dropping the first `strip` path parts."""
    target.mkdir(parents=True, exist_ok=True)
    root = target.resolve()
    with zipfile.ZipFile(archive_path) as archive:
        for item in archive.infolist():
            parts = safe_parts(item.filename)[strip:]
            if not parts:
                continue
            destination = target.joinpath(*parts)
            if not destination.resolve().is_relative_to(root):
                raise ValueError('Archive entry outside its folder: ' + item.filename)
            if item.is_dir():
                destination.mkdir(parents=True, exist_ok=True)
            else:
                destination.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(item) as source, destination.open('xb') as sink:
                    shutil.copyfileobj(source, sink)


def replaced(path, wheels):
    """Whether a file of the legacy payload belongs to a library a pinned wheel replaces."""
    tops = {wheel['package'] for wheel in wheels} | {f"{wheel['name']}-{wheel['replaces']}.dist-info" for wheel in wheels}
    return path.startswith(SITE) and path[len(SITE):].split('/')[0].lower() in {top.lower() for top in tops}


def launcher(path):
    """Whether a file is one of the command-line launchers pip writes into site-packages/bin: each
    holds the path of the machine that installed it and works nowhere else."""
    return path.casefold().startswith((SITE + 'bin/').casefold())


def install(wheel, folder, libraries):
    """Unpacks a pinned wheel: its own package and metadata only, over nothing."""
    path = folder / wheel['file']
    if is_link(path):
        raise ValueError('Wheel must not be a link: ' + wheel['file'])
    try:
        st = path.lstat()
    except FileNotFoundError as exc:
        raise ValueError('Wheel missing or changed: ' + wheel['file']) from exc
    if not stat.S_ISREG(st.st_mode) or st.st_size != wheel['bytes'] or digest(path) != wheel['sha256']:
        raise ValueError('Wheel missing or changed: ' + wheel['file'])
    info = f"{wheel['name']}-{wheel['version']}.dist-info"
    with zipfile.ZipFile(path) as archive:
        for name in archive.namelist():
            if safe_parts(name)[0] not in (wheel['package'], info):
                raise ValueError('Unexpected file in the wheel: ' + name)
    for top in (wheel['package'], info):
        if (libraries / top).exists() or is_link(libraries / top):
            raise ValueError('The library to replace is still there: ' + top)
    unpack(path, libraries, 0)


def copy_listed_files(source, app, records, source_label, skip=None):
    """Copies only files listed in a pinned manifest, checking path, type, size and SHA-256."""
    if not isinstance(records, list) or not records:
        raise ValueError(f'{source_label} manifest has no files listed.')
    seen = set()
    checked_dirs = {source}
    listed = {}
    for record in records:
        if not isinstance(record, dict):
            raise ValueError(f'Invalid file entry in {source_label} manifest.')
        relative = record.get('path')
        expected_bytes = record.get('bytes')
        expected_sha256 = record.get('sha256')
        if (not isinstance(relative, str) or not relative.startswith('.runtime/') or relative.endswith('/')
                or '\\' in relative or ':' in relative or '\x00' in relative):
            raise ValueError(f'Unexpected payload entry: {relative!r}')
        parts = PurePosixPath(relative).parts
        if len(parts) < 2 or parts[0] != '.runtime' or '..' in parts or '.' in parts or '/'.join(parts) != relative:
            raise ValueError('Unexpected payload entry: ' + relative)
        if isinstance(expected_bytes, bool) or not isinstance(expected_bytes, int) or expected_bytes < 0:
            raise ValueError('Invalid byte size in manifest for: ' + relative)
        if not isinstance(expected_sha256, str) or len(expected_sha256) != 64:
            raise ValueError('Invalid SHA-256 in manifest for: ' + relative)
        folded = relative.casefold()
        if folded in seen:
            raise ValueError('Duplicate payload entry: ' + relative)
        seen.add(folded)
        if skip and skip(relative):
            continue

        current = source
        for part in parts[:-1]:
            current = current / part
            if current not in checked_dirs:
                if is_link(current):
                    raise ValueError(f'{source_label} contains a link directory: {current.relative_to(source).as_posix()}')
                try:
                    dir_stat = current.lstat()
                except FileNotFoundError as exc:
                    raise ValueError(f'{source_label} file changed or missing: {relative}') from exc
                if not stat.S_ISDIR(dir_stat.st_mode):
                    raise ValueError(f'{source_label} non-directory parent for: {relative}')
                checked_dirs.add(current)

        origin = current / parts[-1]
        if is_link(origin):
            raise ValueError(f'{source_label} file is a link: {relative}')
        try:
            file_stat = origin.lstat()
        except FileNotFoundError as exc:
            raise ValueError(f'{source_label} file changed or missing: {relative}') from exc
        if not stat.S_ISREG(file_stat.st_mode) or file_stat.st_size != expected_bytes:
            raise ValueError(f'{source_label} file changed or missing: {relative}')

        destination = app.joinpath(*parts)
        destination.parent.mkdir(parents=True, exist_ok=True)
        hasher = hashlib.sha256()
        written = 0
        try:
            with origin.open('rb') as src, destination.open('xb') as dst:
                if not stat.S_ISREG(os.fstat(src.fileno()).st_mode):
                    raise ValueError(f'{source_label} file is not a regular file: {relative}')
                while True:
                    chunk = src.read(COPY_CHUNK_BYTES)
                    if not chunk:
                        break
                    hasher.update(chunk)
                    dst.write(chunk)
                    written += len(chunk)
        except Exception:
            destination.unlink(missing_ok=True)
            raise
        if written != expected_bytes or hasher.hexdigest() != expected_sha256:
            destination.unlink(missing_ok=True)
            raise ValueError(f'{source_label} file changed or missing: {relative}')
        listed[relative] = expected_sha256
    return listed


def verify_pins(repo, data, listed, source_label, skip=()):
    skipped = set(skip)
    for relative, (sha256, git_sha1) in pins(repo).items():
        if relative in skipped:
            continue
        if not sha256 and not git_sha1:
            raise ValueError('Lock entry has no hash: ' + relative)
        if '.runtime/' + relative not in listed:
            raise ValueError(f'Pinned file missing from the {source_label}: {relative}')
        copied = data / relative
        if sha256 and digest(copied) != sha256:
            raise ValueError('Pinned file differs from the current lock: ' + relative)
        if git_sha1 and git_blob_sha1(copied.read_bytes()) != git_sha1:
            raise ValueError('Pinned OCR metadata differs from the current lock: ' + relative)


def verify_llama_server(data):
    llama = data / 'translator' / 'llama'
    if not llama.is_dir():
        raise ValueError('Unpacked llama-server directory is missing: .runtime/translator/llama')
    servers = [path for path in llama.rglob('*') if path.is_file() and path.name.lower() == 'llama-server.exe']
    if len(servers) != 1:
        raise ValueError(f'Expected exactly one llama-server.exe, found {len(servers)}.')


def verify_required_runtime(data):
    libraries = data / 'reader-venv' / 'Lib' / 'site-packages'
    for required in REQUIRED_LIBRARIES:
        if not (libraries / required).is_file():
            raise ValueError('Library missing from the payload: ' + required)
    verify_llama_server(data)
    if not (data / 'ctd' / 'vendor' / 'LICENSE').is_file():
        raise ValueError('The CTD source has no LICENSE (GPL-3.0 must ship with it).')
    return libraries


def probe_libraries(app, repo, libraries):
    probe = app / 'payload-probe.json'
    probe.write_text(json.dumps([str(libraries)]), encoding='utf-8')
    try:
        checked = subprocess.run(
            [sys.executable, '-I', '-B', str(repo / 'reader' / 'check_dependencies.py'), str(probe)],
            capture_output=True, text=True, encoding='utf-8', check=True,
        )
        lines = checked.stdout.strip().splitlines()
        if not lines:
            raise ValueError('Dependency probe produced no output.')
        result = json.loads(lines[-1])
        if not result.get('compatible'):
            raise ValueError('Libraries do not import from the new place: ' + '; '.join(result.get('issues', [])))
    finally:
        probe.unlink(missing_ok=True)


def write_manifest(app, data, repo, wheels, source_text):
    files = []
    for path in sorted(data.rglob('*')):
        if is_link(path):
            raise ValueError('Unexpected link in staged payload: ' + path.relative_to(app).as_posix())
        if '__pycache__' in path.parts or path.suffix in ('.pyc', '.pyo'):
            if path.is_file():
                path.unlink()
            continue
        if path.is_file():
            files.append({'path': path.relative_to(app).as_posix(), 'sha256': digest(path), 'bytes': path.stat().st_size})
    for path in sorted(data.rglob('__pycache__'), reverse=True):
        shutil.rmtree(path, ignore_errors=False)
    manifest = {
        'schemaVersion': 2,
        'source': source_text,
        'components': list(REQUIRED_COMPONENTS),
        'translationModelBundled': False,
        'requirementsSha256': digest(repo / 'packaging' / 'requirements-windows.lock.txt'),
        'wheels': [{key: wheel[key] for key in ('name', 'version', 'sha256')} for wheel in wheels],
        'files': files,
    }
    (app / 'payload.json').write_text(json.dumps(manifest, indent=2), encoding='utf-8')
    return files


def prepare_stage(app, repo):
    require_real_dir(app, 'Target app folder')
    require_real_dir(repo, 'Repository folder')
    app = app.resolve()
    repo = repo.resolve()
    data = app / '.runtime'
    if data.exists() or is_link(data):
        raise ValueError('The payload must start in an empty build stage.')
    lock = json.loads((repo / 'packaging' / 'runtime-lock.json').read_text('utf-8'))
    return app, repo, data, lock


def finalize_stage(app, data, repo, wheels, source_text):
    libraries = verify_required_runtime(data)
    probe_libraries(app, repo, libraries)
    return write_manifest(app, data, repo, wheels, source_text)


def stage_from_020(source, app, repo, wheel_folder):
    app, repo, data, lock = prepare_stage(app, repo)
    require_real_dir(source, 'legacy payload folder')
    require_real_dir(wheel_folder, 'Wheels folder')
    source = source.resolve()
    wheel_folder = wheel_folder.resolve()

    desktop = source / 'desktop'
    if is_link(desktop):
        raise ValueError(f'legacy desktop folder must not be a link: {desktop}')
    manifest_sha256 = lock.get('payload', {}).get('manifestSha256')
    if not isinstance(manifest_sha256, str) or len(manifest_sha256) != 64:
        raise ValueError('packaging/runtime-lock.json is missing a valid payload.manifestSha256 pin.')
    listing = read_regular_bytes(desktop / 'background-payload.json', MAX_MANIFEST_BYTES, 'legacy payload manifest')
    if hashlib.sha256(listing).hexdigest() != manifest_sha256:
        raise ValueError('The list of the legacy payload is not the pinned one.')
    payload = json.loads(listing.decode('utf-8'))
    if (not isinstance(payload, dict)
            or payload.get('schemaVersion') != 1
            or payload.get('components') != REQUIRED_COMPONENTS
            or payload.get('translationModelBundled') is not False):
        raise ValueError('Not a legacy background payload manifest.')

    wheels = lock['wheels']
    listed = copy_listed_files(source, app, payload.get('files'), 'legacy payload', skip=lambda relative: launcher(relative) or replaced(relative, wheels))
    verify_pins(repo, data, listed, 'legacy payload')

    libraries = data / 'reader-venv' / 'Lib' / 'site-packages'
    for wheel in wheels:
        install(wheel, wheel_folder, libraries)

    llama = data / 'translator' / 'llama'
    unpack(data / 'translator' / 'llama-vulkan.zip', llama, 0)
    verify_llama_server(data)
    (data / 'translator' / 'llama-vulkan.zip').unlink()
    vendor = data / 'ctd' / 'vendor'
    unpack(data / 'ctd' / 'source.zip', vendor, 1)

    files = finalize_stage(app, data, repo, wheels, 'legacy background payload, verified file by file')
    print(json.dumps({'payloadFiles': len(files), 'bytes': sum(file['bytes'] for file in files), 'copiedFrom020': len(listed), 'libraryProbe': True}), flush=True)


def stage_from_built(built_source, app, repo):
    app, repo, data, lock = prepare_stage(app, repo)
    require_real_dir(built_source, 'Built payload folder')
    built_source = built_source.resolve()

    built_lock = lock.get('payload', {}).get('built')
    if (not isinstance(built_lock, dict)
            or not isinstance(built_lock.get('version'), str) or not built_lock['version']
            or not isinstance(built_lock.get('manifestSha256'), str) or len(built_lock['manifestSha256']) != 64):
        raise ValueError('packaging/runtime-lock.json is missing a valid payload.built pin.')

    listing = read_regular_bytes(built_source / 'payload.json', MAX_MANIFEST_BYTES, 'Built payload manifest')
    actual_hash = hashlib.sha256(listing).hexdigest()
    if actual_hash != built_lock['manifestSha256']:
        raise ValueError(
            f"Built payload manifest SHA-256 does not match packaging/runtime-lock.json "
            f"(expected {built_lock['manifestSha256']}, got {actual_hash})."
        )
    payload = json.loads(listing.decode('utf-8'))
    if (not isinstance(payload, dict)
            or payload.get('schemaVersion') != 2
            or payload.get('components') != REQUIRED_COMPONENTS
            or payload.get('translationModelBundled') is not False):
        raise ValueError('Not a valid built background payload manifest.')

    expected_requirements = digest(repo / 'packaging' / 'requirements-windows.lock.txt')
    if payload.get('requirementsSha256') != expected_requirements:
        raise ValueError(
            'Built payload requirementsSha256 differs from packaging/requirements-windows.lock.txt; '
            'a changed lock requires a new verified build or --source mode.'
        )
    wheels = lock['wheels']
    expected_wheels = [{key: wheel[key] for key in ('name', 'version', 'sha256')} for wheel in wheels]
    if payload.get('wheels') != expected_wheels:
        raise ValueError(
            'Built payload wheels differ from packaging/runtime-lock.json; '
            'a changed wheel lock requires a new verified build or --source mode.'
        )

    listed = copy_listed_files(built_source, app, payload.get('files'), 'built payload', skip=launcher)
    verify_pins(repo, data, listed, 'built payload', skip=('translator/llama-vulkan.zip',))
    if (data / 'translator' / 'llama-vulkan.zip').exists() or is_link(data / 'translator' / 'llama-vulkan.zip'):
        raise ValueError('Built payload must not contain translator/llama-vulkan.zip.')

    source_text = f"{built_lock['version']} build payload, verified file by file"
    files = finalize_stage(app, data, repo, wheels, source_text)
    print(json.dumps({'payloadFiles': len(files), 'bytes': sum(file['bytes'] for file in files), 'copiedFromBuild': len(listed), 'libraryProbe': True}), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--source', type=Path, help='app folder of a legacy background-payload delivery')
    mode.add_argument('--built', type=Path, help='app folder of an earlier verified build')
    parser.add_argument('--app', type=Path, required=True)
    parser.add_argument('--repo', type=Path, required=True)
    parser.add_argument('--wheels', type=Path)
    arguments = parser.parse_args()
    if arguments.source is not None:
        if arguments.wheels is None:
            parser.error('--wheels is required with --source')
        stage_from_020(arguments.source, arguments.app, arguments.repo, arguments.wheels)
    else:
        if arguments.wheels is not None:
            parser.error('--wheels is not used with --built')
        stage_from_built(arguments.built, arguments.app, arguments.repo)
