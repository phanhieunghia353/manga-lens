"""Exports the committed tree (HEAD) of the repository, for the release build.

The release ZIP is built from this export, never from the working tree, so a
file that is not in the commit (untracked, ignored, or changed) cannot reach it.

  python scripts/release-source.py export --repo <repo> --out <folder>

Prints {"commit": <sha>, "time": <commit time, ISO 8601>} as one JSON line.
"""
import argparse
import json
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path, PurePosixPath

GIT_TIMEOUT = 300
# Names Windows reserves for devices, with or without an extension.
RESERVED = {'CON', 'PRN', 'AUX', 'NUL', 'CONIN$', 'CONOUT$',
            *(f'{device}{n}' for device in ('COM', 'LPT') for n in [*'123456789', '\u00b9', '\u00b2', '\u00b3'])}
MAX_PATH = 200


def git(repo, *args):
    return subprocess.run(['git', '-C', str(repo), *args], check=True, capture_output=True, timeout=GIT_TIMEOUT).stdout


def check_windows_name(name):
    """Refuses a path Windows cannot hold as the commit has it: a reserved
    device name in any part, a part ending in a dot or a space, or a path
    longer than MAX_PATH characters."""
    if len(name) > MAX_PATH:
        raise RuntimeError(f'path longer than {MAX_PATH} characters in the export: {name[:60]}...')
    for part in PurePosixPath(name).parts:
        # Windows drops spaces before the extension too: 'NUL .txt' is NUL.
        if part.split('.', 1)[0].rstrip(' ').upper() in RESERVED:
            raise RuntimeError(f'Windows reserved name in the export: {name}')
        if part.endswith(('.', ' ')):
            raise RuntimeError(f'name ending in a dot or a space in the export: {name}')


def extract_tar(tar_path, out):
    """Extracts `tar_path` into `out`: regular files and folders only, every
    name relative and inside `out`, and every name one Windows can hold
    distinctly; anything else refuses the whole export before a byte is written."""
    out = Path(out)
    with tarfile.open(tar_path, 'r:') as archive:
        members = archive.getmembers()
        seen = {}
        for member in members:
            name = member.name
            parts = PurePosixPath(name).parts
            if not (member.isfile() or member.isdir()):
                raise RuntimeError(f'not a regular file or folder in the export: {name}')
            if name.startswith(('/', '\\')) or ':' in name or '\\' in name or '..' in parts:
                raise RuntimeError(f'unsafe path in the export: {name}')
            check_windows_name(name)
            # Two names Windows would write to the same file.
            folded = name.rstrip('/').casefold()
            if folded in seen and seen[folded] != name.rstrip('/'):
                raise RuntimeError(f'names that differ only in case in the export: {seen[folded]} and {name}')
            seen[folded] = name.rstrip('/')
        # filter='data' checks the same again (and drops modes it should not keep).
        archive.extractall(out, members=members, filter='data')


def export(repo, out):
    repo, out = Path(repo), Path(out)
    if out.exists():
        raise RuntimeError(f'{out} already exists; the build removes it first.')
    # The commit first; the clean check and the archive are then about it.
    commit = git(repo, 'rev-parse', 'HEAD').decode('ascii').strip()
    if git(repo, 'status', '--porcelain', '--untracked-files=no').strip():
        raise RuntimeError('Tracked files have changes. Commit first: the ZIP must match a commit.')
    time = git(repo, 'show', '-s', '--format=%cI', commit).decode('ascii').strip()
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out.parent) as scratch:
        tar_path = Path(scratch) / 'source.tar'
        # The blobs as committed: no line-ending conversion from this machine's
        # git settings (the repository's .gitattributes still applies).
        git(repo, '-c', 'core.autocrlf=false', 'archive', '--format=tar', '-o', str(tar_path), commit)
        partial = Path(scratch) / 'tree'
        partial.mkdir()
        extract_tar(tar_path, partial)
        partial.rename(out)
    return {'commit': commit, 'time': time}


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest='command', required=True)
    command = commands.add_parser('export')
    command.add_argument('--repo', type=Path, required=True)
    command.add_argument('--out', type=Path, required=True)
    arguments = parser.parse_args()
    try:
        print(json.dumps(export(arguments.repo, arguments.out)))
    except (RuntimeError, subprocess.SubprocessError, tarfile.TarError, OSError) as error:
        print(f'release-source: {error}', file=sys.stderr)
        sys.exit(1)


if __name__ == '__main__':
    main()
