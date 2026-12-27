"""Check the release ZIPs as a user receives them; never reads credentials or a user runtime.

    python -I -B scripts/verify-release.py --output <folder> --version <version> [--commit <sha>]

The portable ZIP must:
- hold only `Manga-Lens-Local/...` entries, no `..`, no drive letters, no case-insensitive duplicates;
- hold no `.env`, no GGUF, no settings, pairing, cache or log of anyone;
- name no folder of the machine that runs this check (home, repository, cargo): the build runs it;
- match its FILES-SHA256SUMS.txt for every file, and payload.json for every file of app/.runtime;
- carry every pin of reader/*-lock.json with the same hash, llama-server unpacked, the CTD source with its LICENSE;
- have MangaLens.exe and Uninstall.exe as x64 PE files, and both extensions at this version.
"""
import sys

if not __debug__:
    sys.exit('verify-release: every check is an assert; run without -O.')

import argparse
import hashlib
import importlib.util
import json
import os
import stat
import struct
import unicodedata
import zipfile
from pathlib import Path, PurePosixPath

PREFIX = 'Manga-Lens-Local/'
# The device names the source export refuses, so both checks agree.
_source_spec = importlib.util.spec_from_file_location('release_source', Path(__file__).with_name('release-source.py'))
_source = importlib.util.module_from_spec(_source_spec)
_source_spec.loader.exec_module(_source)
RESERVED = _source.RESERVED
# Characters Windows refuses in a file name.
FORBIDDEN = frozenset('<>:"|?*') | frozenset(map(chr, range(32)))
REQUIRED = ['MangaLens.exe', 'Uninstall.exe', 'START-HERE.html', 'FILES-SHA256SUMS.txt', 'portable-manifest.json',
            'runtimes/python/python.exe', 'runtimes/python/LICENSE.txt',
            'app/payload.json', 'app/THIRD_PARTY.md', 'app/THIRD_PARTY-RUST.md', 'app/CHANGELOG.md',
            'app/reader/service.py', 'app/reader/ctd_service.py', 'app/reader/launch_local.py', 'app/reader/translator-lock.json',
            'app/dist/chromium/manifest.json', 'app/dist/firefox/manifest.json',
            'app/.runtime/ctd/source.zip', 'app/.runtime/ctd/vendor/LICENSE', 'app/.runtime/translator/LICENSE-llama.cpp']
# Files a user's run creates; none may ship.
PRIVATE = ['settings.json', 'paired-clients.json', 'installation-id', 'access-locked', 'app.lock', 'save-journal.json', 'auth-token',
           'desktop-preferences.json', 'portable-location.json', 'preferences-v2.json', 'preferences.json']
LIBRARIES = ['torch/__init__.py', 'torch/lib/torch_cpu.dll', 'manga_ocr/ocr.py', 'transformers/__init__.py', 'cv2/__init__.py', 'onnxruntime/__init__.py']


def sha(content):
    return hashlib.sha256(content).hexdigest()


def is_x64_pe(content):
    if content[:2] != b'MZ':
        return False
    offset = struct.unpack_from('<I', content, 0x3C)[0]
    return content[offset:offset + 4] == b'PE\0\0' and struct.unpack_from('<H', content, offset + 4)[0] == 0x8664


def verify_payload(archive, names):
    app = PREFIX + 'app/'
    payload = json.loads(archive.read(app + 'payload.json'))
    assert payload['schemaVersion'] == 2 and payload['components'] == ['detector', 'ocr', 'restorer'] and payload['translationModelBundled'] is False
    listed = set()
    for record in payload['files']:
        path = record['path']
        assert path.startswith('.runtime/') and '..' not in PurePosixPath(path).parts and path not in listed, path
        content = archive.read(app + path)
        assert len(content) == record['bytes'] and sha(content) == record['sha256'], path
        listed.add(path)
    # As Windows compares names: an `.RUNTIME/` member is in the same folder and must be listed too.
    shipped = {name[len(app):] for name in names if name.casefold().startswith((app + '.runtime/').casefold())}
    assert listed == shipped, f'payload.json and the ZIP differ: {sorted(listed ^ shipped)[:5]}'

    read = lambda name: json.loads(archive.read(app + 'reader/' + name))
    ctd, ocr, lama, llm = (read(name + '-lock.json') for name in ['ctd', 'ocr', 'restorer', 'translator'])
    pins = {'ctd/comictextdetector.onnx': ctd['modelSha256'], 'ctd/source.zip': ctd['sourceSha256'], 'restorer/lama.onnx': lama['sha256'],
            'translator/LICENSE-llama.cpp': llm['runtime']['licenseSha256']}
    snapshot = 'model-cache/models--' + ocr['repo'].replace('/', '--') + '/snapshots/' + ocr['revision']
    for file in ocr['files']:
        if file.get('sha256'):
            pins[snapshot + '/' + file['name']] = file['sha256']
        else:
            content = archive.read(app + '.runtime/' + snapshot + '/' + file['name'])
            assert hashlib.sha1(b'blob ' + str(len(content)).encode() + b'\0' + content).hexdigest() == file['gitSha1'], file['name']
    for model, entry in read('ocr-catalog-lock.json')['models'].items():
        for name, record in entry['files'].items():
            pins['ocr-models/' + model + '/' + name] = record['sha256']
    for model, entry in read('detector-catalog-lock.json')['models'].items():
        for name, record in entry.get('files', {}).items():
            pins['detector-models/' + model + '/' + name] = record['sha256']
    restoration = restoration_files(shipped)
    assert restoration == ['.runtime/restorer/lama.onnx'], f'unexpected restoration files: {restoration}'
    for path, expected in pins.items():
        assert sha(archive.read(app + '.runtime/' + path)) == expected, path
    servers = [name for name in shipped if name.startswith('.runtime/translator/llama/') and name.lower().endswith('/llama-server.exe')]
    assert len(servers) == 1, servers
    assert not any(name.endswith('llama-vulkan.zip') for name in shipped), 'the llama archive is unpacked, not shipped'
    for library in LIBRARIES:
        assert '.runtime/reader-venv/Lib/site-packages/' + library in shipped, library
    return len(listed)


def restoration_files(shipped):
    """The files of the restoration model and of its source weights, as Windows compares names."""
    return sorted(name for name in shipped if name.casefold().startswith(('.runtime/restorer/', '.runtime/restorer-source/')))


def zip_names(version):
    return [f'manga-lens-local-windows-x64-{version}.zip', f'manga-lens-chromium-{version}.zip', f'manga-lens-firefox-{version}.zip']


def check_sums(lines, version):
    """The SHA256SUMS lines: exactly the three ZIPs of `version`, once each,
    each with a 64-hex SHA-256. Returns {name: sha256}."""
    expected = zip_names(version)
    found = {}
    for line in lines:
        digest, separator, name = line.partition('  ')
        if not separator or len(digest) != 64 or any(ch not in '0123456789abcdef' for ch in digest):
            raise ValueError(f'malformed SHA256SUMS line: {line!r}')
        if name not in expected or name in found:
            raise ValueError(f'unexpected or repeated name in SHA256SUMS: {name!r}')
        found[name] = digest
    if sorted(found) != sorted(expected):
        raise ValueError(f'SHA256SUMS lists {sorted(found)}, expected {sorted(expected)}')
    return found


def raw_names(archive):
    """Member names as stored: zipfile turns a backslash into '/' in
    namelist() on Windows, so a check of namelist() cannot see one."""
    return [info.orig_filename for info in archive.infolist()]


def check_member_names(names, what):
    """Every member of a shipped ZIP is a plain relative file path
    (write-zip.py writes files only) that Windows writes as stored, and no two
    are the same name on Windows. Refuses directory entries, backslashes,
    empty, '.' or '..' components, a device name in any component (also before
    an extension or spaces: 'NUL .txt'), a component ending in a dot or a space
    (Windows drops it, so 'a.js.' would land on 'a.js'), characters Windows
    refuses, a component longer than Windows allows (255), names equal after
    NFC normalisation and Unicode case folding, and a file that is also a
    folder of another member."""
    seen = {}
    folders = set()
    for name in names:
        parts = name.split('/')
        if '\\' in name or any(part in ('', '.', '..') for part in parts):
            raise ValueError(f'{what}: bad member name {name!r}')
        for part in parts:
            if (part.split('.', 1)[0].rstrip(' ').upper() in RESERVED or part.endswith(('.', ' '))
                    or not FORBIDDEN.isdisjoint(part) or len(part) > 255):
                raise ValueError(f'{what}: {name!r} is not a name Windows writes as stored')
        key = unicodedata.normalize('NFC', name).casefold()
        if key in seen:
            raise ValueError(f'{what}: {name!r} and {seen[key]!r} are one name on Windows')
        seen[key] = name
        folded = key.split('/')
        folders.update('/'.join(folded[:end]) for end in range(1, len(folded)))
    both = sorted(folders.intersection(seen))
    if both:
        raise ValueError(f'{what}: {seen[both[0]]!r} is a file and also a folder of another member')


def check_member_kinds(infos, what):
    """Every member is a regular file: no directory entry, and no Unix file type
    other than none or a regular file (an extractor that honours the mode
    would write a symbolic link or a folder instead)."""
    for info in infos:
        kind = stat.S_IFMT(info.external_attr >> 16)
        if info.is_dir() or kind not in (0, stat.S_IFREG):
            raise ValueError(f'{what}: {info.orig_filename!r} is not a regular file')


def check_member_policy(names):
    """What the portable ZIP may hold, compared as Windows compares names (case-insensitively)."""
    runtime = (PREFIX + 'runtimes/python/').casefold()
    private = {name.casefold() for name in PRIVATE}
    for name in names:
        parts = PurePosixPath(name).parts
        folded = [part.casefold() for part in parts]
        assert name.startswith(PREFIX) and '..' not in parts and ':' not in name and '\\' not in name, name
        assert folded[-1] != '.env' and not name.casefold().endswith(('.gguf', '.partial', '.log')), name
        # The pinned Python runtime ships the standard library's bytecode; nothing else may.
        if not name.casefold().startswith(runtime):
            assert '__pycache__' not in folded and not name.casefold().endswith('.pyc'), name
        assert folded[-1] not in private, name
        assert not (len(parts) > 3 and folded[2] == '.runtime' and folded[3] in ('cache', 'logs', 'temp', 'models')), name


def machine_folders():
    """The folders of this machine whose paths a build could leave in a file."""
    root = Path(__file__).resolve().parents[1]
    # A build runs from its export, <repository>/.runtime/release-src.
    if (root.parent.name, root.name) == ('.runtime', 'release-src'):
        root = root.parents[1]
    return [Path.home(), root, *(Path(os.environ[name]) for name in ('CARGO_HOME', 'CARGO_TARGET_DIR') if os.environ.get(name))]


def check_machine_folders(name, content, folders):
    """No file names one of `folders`, as text, escaped text or UTF-16. The pinned Python runtime
    is not looked at: its files carry the paths of the people who built it."""
    if name.casefold().startswith((PREFIX + 'runtimes/python/').casefold()):
        return
    content = content.lower()
    for folder in map(Path, folders):
        if folder == Path(folder.anchor):
            continue
        path = str(folder) + '\\'
        for spelling in (path.encode(), path.replace('\\', '\\\\').encode(), path.replace('\\', '/').encode(), path.encode('utf-16-le')):
            if spelling.lower() in content:  # bytes.lower() on both sides: they must fold alike
                raise ValueError(f'{name} holds a path of this machine: {folder}')


def manifest_files(manifest):
    """The files an extension manifest names."""
    background, action = manifest.get('background', {}), manifest.get('action', {})
    named = [background.get('service_worker'), *background.get('scripts', []),
             action.get('default_popup'), manifest.get('options_ui', {}).get('page'), manifest.get('options_page')]
    for script in manifest.get('content_scripts', []):
        named += [*script.get('js', []), *script.get('css', [])]
    named += list(manifest.get('icons', {}).values())
    icon = action.get('default_icon')
    named += list(icon.values()) if isinstance(icon, dict) else [icon]
    return [name for name in named if name]


def check_extension_files(manifest, files, browser):
    """Every file the manifest names is in the extension folder."""
    for name in manifest_files(manifest):
        if name not in files:
            raise ValueError(f'{browser}: the manifest names {name!r}, which is not in the extension')


def check_extension_copy(portable, extension, browser):
    """The standalone extension ZIP holds exactly the files of
    app/dist/<browser>/ in the portable ZIP, byte for byte."""
    prefix = PREFIX + f'app/dist/{browser}/'
    # A repeated (or case-twin) entry could hide bytes behind another of the same name.
    check_member_names(raw_names(extension), f'{browser} extension ZIP')
    alone_list = extension.namelist()
    inside = {name[len(prefix):] for name in portable.namelist() if name.startswith(prefix) and not name.endswith('/')}
    alone = set(alone_list)
    if inside != alone:
        raise ValueError(f'{browser}: the extension ZIP and the portable copy differ: {sorted(inside ^ alone)[:5]}')
    for name in alone:
        if extension.read(name) != portable.read(prefix + name):
            raise ValueError(f'{browser}: {name} differs between the extension ZIP and the portable copy')


def verify(output, version, commit=None):
    portable = output / f'manga-lens-local-windows-x64-{version}.zip'
    with zipfile.ZipFile(portable) as archive:
        assert archive.testzip() is None
        check_member_names(raw_names(archive), 'portable ZIP')
        check_member_kinds(archive.infolist(), 'portable ZIP')
        names = archive.namelist()
        check_member_policy(names)
        for required in REQUIRED:
            assert PREFIX + required in names, required
        manifest = json.loads(archive.read(PREFIX + 'portable-manifest.json').decode('utf-8-sig'))
        assert manifest['product'] == 'manga-lens' and manifest['version'] == version and manifest['platform'] == 'windows-x64'
        assert manifest['translationModelBundled'] is False
        if commit:
            assert manifest['sourceCommit'] == commit
        assert manifest['displayVersion'] in archive.read(PREFIX + 'START-HERE.html').decode('utf-8')
        payload_files = verify_payload(archive, names)
        for browser in ['chromium', 'firefox']:
            extension = json.loads(archive.read(PREFIX + f'app/dist/{browser}/manifest.json'))
            assert extension['version'] == version and 'key' not in extension
            folder = PREFIX + f'app/dist/{browser}/'
            check_extension_files(extension, {name[len(folder):] for name in names if name.startswith(folder)}, browser)
            for page in ['options.html', 'popup.html', 'welcome.html']:
                assert '{{APP_VERSION}}' not in archive.read(PREFIX + f'app/dist/{browser}/{page}').decode('utf-8')
        listed = set()
        folders = machine_folders()
        for line in archive.read(PREFIX + 'FILES-SHA256SUMS.txt').decode('utf-8-sig').splitlines():
            digest, name = line.split('  ', 1)
            content = archive.read(PREFIX + name)
            assert sha(content) == digest, name
            check_machine_folders(PREFIX + name, content, folders)
            listed.add(PREFIX + name)
        assert listed == set(names) - {PREFIX + 'FILES-SHA256SUMS.txt'}
        for exe in ['MangaLens.exe', 'Uninstall.exe']:
            assert is_x64_pe(archive.read(PREFIX + exe)), exe
        report = {'portableFiles': len(names), 'payloadFiles': payload_files, 'allFileHashes': 'verified', 'sourceCommit': manifest['sourceCommit']}
    with zipfile.ZipFile(portable) as portable_archive:
        for browser in ['chromium', 'firefox']:
            with zipfile.ZipFile(output / f'manga-lens-{browser}-{version}.zip') as archive:
                assert archive.testzip() is None
                check_member_kinds(archive.infolist(), f'{browser} extension ZIP')
                extension = json.loads(archive.read('manifest.json'))
                assert extension['version'] == version and ('service_worker' in extension['background']) == (browser == 'chromium')
                check_extension_copy(portable_archive, archive, browser)
    sums = check_sums((output / f'SHA256SUMS-{version}.txt').read_text('utf-8-sig').splitlines(), version)
    for name, digest in sums.items():
        with (output / name).open('rb') as stream:
            assert hashlib.file_digest(stream, 'sha256').hexdigest() == digest, name
    print(json.dumps(report))
    return report


def release_assets(output, version):
    """The files a release uploads: the three ZIPs and their checksums."""
    output = Path(output)
    return [output / f'manga-lens-local-windows-x64-{version}.zip', output / f'manga-lens-chromium-{version}.zip',
            output / f'manga-lens-firefox-{version}.zip', output / f'SHA256SUMS-{version}.txt']


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--version', required=True)
    parser.add_argument('--commit')
    arguments = parser.parse_args()
    verify(arguments.output, arguments.version, arguments.commit)
