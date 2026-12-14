"""Writes a release ZIP that depends only on the files' names and bytes.

Entries are sorted by ordinal path, every entry gets the same time (the
commit time, UTC) and the same attributes, and they are deflated by the
pinned Python's zlib, so the same commit gives the same ZIP. Only regular files
are accepted.
An existing ZIP is moved aside, never overwritten.

  python scripts/write-zip.py --source <folder> --dest <zip> --prefix <prefix> --time <ISO 8601>
"""
import argparse
import datetime
import os
import stat
import sys
import uuid
import zipfile
from pathlib import Path

CHUNK = 1 << 20


def refuse_link(path):
    info = os.lstat(path)
    # Windows junctions and other reparse points are links too.
    reparse = getattr(info, 'st_file_attributes', 0) & getattr(stat, 'FILE_ATTRIBUTE_REPARSE_POINT', 0)
    if reparse or stat.S_ISLNK(info.st_mode):
        raise RuntimeError(f'a link, not a folder of its own: {path}')
    return info


def walk_error(error):
    raise RuntimeError(f'cannot read the folder: {error}')


def entries(source):
    """(name, path) of every file under `source`, sorted by name; refuses a
    source that is itself a link or junction, anything inside that is not a
    regular file or folder, and any folder it cannot read."""
    if not stat.S_ISDIR(refuse_link(source).st_mode):
        raise RuntimeError(f'not a folder: {source}')
    found = []
    for folder, directories, files in os.walk(source, followlinks=False, onerror=walk_error):
        for name in directories + files:
            path = Path(folder) / name
            info = os.lstat(path)
            mode = info.st_mode
            # Windows junctions and other reparse points are links too.
            reparse = getattr(info, 'st_file_attributes', 0) & getattr(stat, 'FILE_ATTRIBUTE_REPARSE_POINT', 0)
            if reparse or stat.S_ISLNK(mode) or not (stat.S_ISREG(mode) or stat.S_ISDIR(mode)):
                raise RuntimeError(f'not a regular file or folder: {path}')
            if stat.S_ISREG(mode):
                found.append((path.relative_to(source).as_posix(), path))
    return sorted(found, key=lambda item: item[0])


def dos_time(when):
    """`when` in UTC as a ZIP (DOS) date and time: seconds rounded down to even."""
    utc = when.astimezone(datetime.timezone.utc)
    if utc.year < 1980:
        raise RuntimeError('a ZIP cannot hold times before 1980')
    return (utc.year, utc.month, utc.day, utc.hour, utc.minute, utc.second - utc.second % 2)


def write_zip(source, dest, prefix, when):
    source, dest = Path(source), Path(dest)
    files = entries(source)
    stamp = dos_time(when)
    if dest.exists():
        dest.rename(dest.with_name(f'{dest.name}.previous-{uuid.uuid4().hex}'))
    partial = dest.with_name(dest.name + '.partial')
    try:
        # zlib's default level, from the pinned Python: the same bytes every time.
        with zipfile.ZipFile(partial, 'x', compression=zipfile.ZIP_DEFLATED) as archive:
            for name, path in files:
                info = zipfile.ZipInfo(prefix + name, date_time=stamp)
                info.compress_type = zipfile.ZIP_DEFLATED
                info.create_system = 0
                info.external_attr = 0
                # Known up front, so zipfile picks ZIP64 for a large file itself.
                info.file_size = path.stat().st_size
                with path.open('rb') as reader, archive.open(info, 'w') as writer:
                    for chunk in iter(lambda: reader.read(CHUNK), b''):
                        writer.write(chunk)
        partial.rename(dest)
    except BaseException:
        partial.unlink(missing_ok=True)
        raise


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--source', type=Path, required=True)
    parser.add_argument('--dest', type=Path, required=True)
    parser.add_argument('--prefix', default='')
    parser.add_argument('--time', required=True)
    arguments = parser.parse_args()
    when = datetime.datetime.fromisoformat(arguments.time)
    if when.tzinfo is None:
        sys.exit('write-zip: --time needs a time zone offset')
    try:
        write_zip(arguments.source, arguments.dest, arguments.prefix, when)
    except (RuntimeError, OSError, zipfile.BadZipFile) as error:
        print(f'write-zip: {error}', file=sys.stderr)
        sys.exit(1)


if __name__ == '__main__':
    main()
