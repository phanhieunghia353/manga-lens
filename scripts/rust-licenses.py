"""Write THIRD_PARTY-RUST.md: every crate linked into MangaLens.exe and
Uninstall.exe on Windows x64, its license, and the license files it ships.

    python -I scripts/rust-licenses.py <output.md>

Uses `cargo metadata --locked --offline` only: nothing is built or downloaded.
Build scripts and proc macros are left out: they run at build time and are not
part of the shipped binaries. License files are read from the crate root and
from `LICENSES/` (REUSE layout, used by Slint). A crate that ships no license
file gets its authors listed and a pointer to the standard text of each license
in its expression, taken from another crate of the list that ships exactly that
license. Fails when some license has no text at all.
"""
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TARGET = 'x86_64-pc-windows-msvc'
LICENSE_FILE = re.compile(r'^(licen[cs]e|copying|notice|unlicense|copyright)([-._].*)?$', re.IGNORECASE)


def license_files(folder):
    files = [path for path in folder.iterdir() if path.is_file() and LICENSE_FILE.match(path.name)]
    if (folder / 'LICENSES').is_dir():
        files += [path for path in (folder / 'LICENSES').iterdir() if path.is_file()]
    return sorted(files)


def spdx_ids(expression):
    return sorted({part for part in re.split(r'\s+(?:OR|AND|WITH)\s+|[()/]', expression or '') if part.strip()})


def main(output):
    metadata = json.loads(subprocess.run(['cargo', 'metadata', '--format-version', '1', '--locked', '--offline', '--filter-platform', TARGET],
                                         cwd=ROOT, capture_output=True, text=True, encoding='utf-8', check=True).stdout)
    # `cargo metadata` unifies features across every build; `cargo tree` resolves
    # them as the release build does, so it decides which crates are in the exe.
    tree = subprocess.run(['cargo', 'tree', '--locked', '--offline', '-p', 'manga-lens-app', '-e', 'normal,no-proc-macro', '--target', TARGET, '--prefix', 'none', '-f', '{p}'],
                          cwd=ROOT, capture_output=True, text=True, encoding='utf-8', check=True).stdout
    built = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    members = {packages_id for packages_id in metadata['workspace_members']}
    crates = sorted((package for package in metadata['packages'] if (package['name'], 'v' + package['version']) in built and package['id'] not in members),
                    key=lambda package: (package['name'], package['version']))
    if not crates or len(crates) + 4 < len(built):
        raise SystemExit(f'cargo tree listed {len(built)} crates; matched {len(crates)} in cargo metadata.')

    texts, rows, standard, bare = {}, [], {}, []
    for package in crates:
        keys = []
        for path in license_files(Path(package['manifest_path']).parent):
            text = path.read_text(encoding='utf-8', errors='replace').strip()
            key = hashlib.sha256(text.encode()).hexdigest()[:12]
            texts.setdefault(key, (text, []))[1].append(f"{package['name']} {package['version']} ({path.name})")
            keys.append(key)
            ids = spdx_ids(package.get('license'))
            # A file of a single-license crate is that license's standard text.
            if len(ids) == 1 or path.stem in ids:
                standard.setdefault(path.stem if path.stem in ids else ids[0], key)
        if not keys:
            bare.append(package)
        rows.append([package, keys])

    unresolved = []
    lines = ['# Giấy phép các crate Rust trong MangaLens.exe và Uninstall.exe', '',
             f'Sinh bằng `scripts/rust-licenses.py` từ `Cargo.lock` (target `{TARGET}`). Chỉ gồm crate nằm trong exe; build script và proc macro chạy lúc biên dịch nên không có ở đây. '
             'Văn bản giấy phép chép nguyên từ chính mã nguồn của từng crate. Crate không kèm file giấy phép được ghi tác giả và dẫn tới văn bản chuẩn của giấy phép đó.', '',
             f'{len(crates)} crate.', '', '| Crate | Phiên bản | Giấy phép | Văn bản |', '|---|---|---|---|']
    for package, keys in rows:
        if not keys:
            for spdx in spdx_ids(package.get('license')):
                if spdx in standard:
                    keys.append(standard[spdx])
                else:
                    unresolved.append(f"{package['name']} ({spdx})")
            authors = ', '.join(package.get('authors') or []) or 'không ghi'
            note = f" (không kèm file; tác giả: {authors})"
        else:
            note = ''
        links = ', '.join(f'[{key}](#t-{key})' for key in dict.fromkeys(keys)) or '—'
        lines.append(f"| {package['name']} | {package['version']} | {package.get('license') or 'xem văn bản'}{note} | {links} |")
    if unresolved:
        raise SystemExit('No license text for: ' + ', '.join(unresolved))
    lines += ['', '## Văn bản giấy phép', '']
    for key, (text, owners) in sorted(texts.items(), key=lambda item: item[1][1][0]):
        lines += [f'<a id="t-{key}"></a>', f'### {key}', '', 'Kèm trong: ' + '; '.join(owners), '', '```text', text, '```', '']
    Path(output).write_text('\n'.join(lines), encoding='utf-8', newline='\n')
    print(json.dumps({'crates': len(crates), 'licenseTexts': len(texts), 'withoutOwnFile': len(bare)}))


if __name__ == '__main__':
    main(sys.argv[1])
