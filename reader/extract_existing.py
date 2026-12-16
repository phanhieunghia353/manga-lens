"""Extract only pinned support archives, never copy model weights."""
import json, stat, sys, zipfile
from pathlib import Path, PurePosixPath

plan = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8-sig'))
for key in ('llama', 'ctd'):
    spec = plan[key]
    target = Path(spec['target']).resolve()
    target.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(spec['archive']) as archive:
        for item in archive.infolist():
            parts = PurePosixPath(item.filename).parts
            if (
                '\\' in item.orig_filename
                or not parts
                or '..' in parts
                or PurePosixPath(item.filename).is_absolute()
                or any(':' in p for p in parts)
                or stat.S_ISLNK(item.external_attr >> 16)
            ):
                raise ValueError('Unsafe support archive.')
            if key == 'ctd':
                parts = parts[1:]
            if not parts:
                continue
            file = target.joinpath(*parts)
            if not file.resolve().is_relative_to(target):
                raise ValueError('Archive escaped app data.')
            if item.is_dir():
                file.mkdir(parents=True, exist_ok=True)
                continue
            if item.file_size > 200_000_000:
                raise ValueError('Support file too large.')
            data = archive.read(item)
            if file.exists():
                if not file.is_file() or file.read_bytes() != data:
                    raise ValueError('Support runtime differs; use a clean app or repair installation.')
            else:
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(data)
print('Support runtime prepared from existing archives; no model copied.')
