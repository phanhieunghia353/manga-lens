"""Pinned file/tree integrity verification and import-source binding for Python workers."""
import hashlib
import os
from pathlib import Path, PurePosixPath
import stat
import sys

CHUNK_SIZE = 1024 * 1024  # 1 MiB
_REPARSE_FLAG = getattr(stat, 'FILE_ATTRIBUTE_REPARSE_POINT', 0)
_HEX_CHARS = frozenset('0123456789abcdefABCDEF')


def _is_link_stat(st: os.stat_result) -> bool:
    """True for symbolic links and Windows reparse points (including junctions)."""
    if stat.S_ISLNK(st.st_mode):
        return True
    if _REPARSE_FLAG and (getattr(st, 'st_file_attributes', 0) & _REPARSE_FLAG):
        return True
    return False


def _is_hex(value: object, length: int) -> bool:
    return isinstance(value, str) and len(value) == length and all(ch in _HEX_CHARS for ch in value)


def _validate_size(value: object, label: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f'Invalid pinned byte size for {label}.')
    return value


def _validate_expected_key(rel: object) -> None:
    if (
        not isinstance(rel, str)
        or not rel
        or rel.startswith('/')
        or rel.endswith('/')
        or '\\' in rel
        or ':' in rel
        or '\x00' in rel
    ):
        raise ValueError(f'Invalid pinned relative path: {rel!r}')
    parts = PurePosixPath(rel).parts
    if not parts or '..' in parts or '.' in parts or '/'.join(parts) != rel:
        raise ValueError(f'Invalid pinned relative path: {rel!r}')


def _check_path_under_root(root: Path, target: Path) -> tuple[Path, os.stat_result, str]:
    """Verify `target` lies inside `root` and no component from `root` down to `target`
    is a symlink or reparse point, using `os.lstat` before any `resolve()`."""
    if not isinstance(root, (str, os.PathLike)) or not isinstance(target, (str, os.PathLike)):
        raise ValueError('Pinned root and target must be paths.')
    root_raw = os.fspath(root)
    target_raw = os.fspath(target)
    if '\x00' in root_raw or '\x00' in target_raw:
        raise ValueError('Pinned path must not contain NUL characters.')
    root_path = Path(root_raw)
    target_path = Path(target_raw)
    if '..' in target_path.parts:
        raise ValueError('Pinned path must not contain "..".')

    base = root_path
    try:
        rel = target_path.relative_to(base)
    except ValueError:
        base = root_path.resolve()
        try:
            rel = target_path.relative_to(base)
        except ValueError as exc:
            raise ValueError('Pinned path is outside the app folder.') from exc

    for part in rel.parts:
        if ':' in part or '..' == part:
            raise ValueError(f'Invalid component in pinned path: {part!r}')

    try:
        root_st = os.lstat(base)
    except OSError as exc:
        raise ValueError('App root is missing or inaccessible.') from exc
    if _is_link_stat(root_st) or not stat.S_ISDIR(root_st.st_mode):
        raise ValueError('App root must be a real directory.')

    current = base
    last_st = root_st
    parts = rel.parts
    for index, part in enumerate(parts):
        current = current / part
        rel_so_far = PurePosixPath(*parts[: index + 1]).as_posix()
        try:
            st = os.lstat(current)
        except OSError as exc:
            raise ValueError(f'Pinned path is missing: {rel_so_far}') from exc
        if _is_link_stat(st):
            raise ValueError(f'Pinned path must not be a symlink or reparse point: {rel_so_far}')
        if index < len(parts) - 1 and not stat.S_ISDIR(st.st_mode):
            raise ValueError(f'Pinned path parent is not a directory: {rel_so_far}')
        last_st = st

    rel_display = PurePosixPath(*parts).as_posix() if parts else '.'
    return current, last_st, rel_display


def verify_same_path(root: Path, given: Path, expected: Path) -> Path:
    """Verify `given` and `expected` both sit under `root` without links and refer to the same path."""
    given_checked, _, _ = _check_path_under_root(root, given)
    expected_checked, _, _ = _check_path_under_root(root, expected)
    given_resolved = given_checked.resolve()
    expected_resolved = expected_checked.resolve()
    if given_resolved != expected_resolved:
        raise ValueError('Pinned path does not match the expected app location.')
    return expected_resolved


def git_blob_sha1(data: bytes) -> str:
    """Return git blob SHA-1 hex digest: sha1(b'blob <len>\\0' + data)."""
    if not isinstance(data, (bytes, bytearray, memoryview)):
        raise TypeError('git_blob_sha1 requires bytes.')
    header = f'blob {len(data)}\0'.encode('ascii')
    hasher = hashlib.sha1()
    hasher.update(header)
    hasher.update(data)
    return hasher.hexdigest()


def verify_tree(root: Path, folder: Path, expected: dict[str, dict]) -> None:
    """Verify `folder` under `root` contains exactly the regular files in `expected`,
    with no symlinks or reparse points on the way or inside, and matching sizes/hashes."""
    if not isinstance(expected, dict):
        raise ValueError('Expected pinned file map must be a dict.')

    parsed: dict[str, tuple[int | None, str | None, str | None]] = {}
    for rel, record in expected.items():
        _validate_expected_key(rel)
        if not isinstance(record, dict):
            raise ValueError(f'Invalid pinned record for: {rel}')
        raw_size = record.get('bytes')
        size = _validate_size(raw_size, rel) if raw_size is not None else None
        raw_sha256 = record.get('sha256')
        raw_git_sha1 = record.get('gitSha1')
        if raw_sha256 is None and raw_git_sha1 is None:
            raise ValueError(f'Pinned record has no hash for: {rel}')
        if raw_sha256 is not None and not _is_hex(raw_sha256, 64):
            raise ValueError(f'Invalid pinned SHA-256 for: {rel}')
        if raw_git_sha1 is not None and not _is_hex(raw_git_sha1, 40):
            raise ValueError(f'Invalid pinned gitSha1 for: {rel}')
        parsed[rel] = (
            size,
            raw_sha256.lower() if raw_sha256 is not None else None,
            raw_git_sha1.lower() if raw_git_sha1 is not None else None,
        )

    target_dir, dir_st, rel_dir = _check_path_under_root(root, folder)
    if not stat.S_ISDIR(dir_st.st_mode):
        raise ValueError(f'Pinned folder is not a directory: {rel_dir}')

    found: dict[str, tuple[Path, os.stat_result]] = {}
    stack: list[tuple[Path, tuple[str, ...]]] = [(target_dir, ())]
    while stack:
        current_dir, prefix = stack.pop()
        try:
            with os.scandir(current_dir) as entries:
                for entry in entries:
                    rel_parts = prefix + (entry.name,)
                    rel_posix = PurePosixPath(*rel_parts).as_posix()
                    try:
                        is_sym = entry.is_symlink()
                        st = os.lstat(entry.path)
                    except OSError as exc:
                        raise ValueError(f'Cannot inspect pinned entry: {rel_posix}') from exc
                    if is_sym or _is_link_stat(st):
                        raise ValueError(f'Pinned folder contains symlink or reparse point: {rel_posix}')
                    if stat.S_ISDIR(st.st_mode):
                        stack.append((Path(entry.path), rel_parts))
                    elif stat.S_ISREG(st.st_mode):
                        found[rel_posix] = (Path(entry.path), st)
                    else:
                        raise ValueError(f'Pinned folder contains non-regular entry: {rel_posix}')
        except OSError as exc:
            rel_current = PurePosixPath(*prefix).as_posix() if prefix else rel_dir
            raise ValueError(f'Cannot read pinned folder: {rel_current}') from exc

    expected_keys = set(parsed)
    found_keys = set(found)
    missing = sorted(expected_keys - found_keys)
    if missing:
        raise ValueError(f'Missing pinned file: {missing[0]}')
    extra = sorted(found_keys - expected_keys)
    if extra:
        raise ValueError(f'Unexpected file in pinned folder: {extra[0]}')

    # Check sizes from lstat before opening any file.
    for rel in sorted(parsed):
        expected_size, _, _ = parsed[rel]
        if expected_size is not None and found[rel][1].st_size != expected_size:
            raise ValueError(f'Pinned file size mismatch: {rel}')

    for rel in sorted(parsed):
        expected_size, expected_sha256, expected_git_sha1 = parsed[rel]
        file_path, _ = found[rel]
        try:
            with open(file_path, 'rb') as stream:
                fst = os.fstat(stream.fileno())
                if not stat.S_ISREG(fst.st_mode):
                    raise ValueError(f'Pinned entry is not a regular file: {rel}')
                if expected_size is not None and fst.st_size != expected_size:
                    raise ValueError(f'Pinned file size mismatch: {rel}')
                sha256_hasher = hashlib.sha256() if expected_sha256 is not None else None
                git_hasher = hashlib.sha1() if expected_git_sha1 is not None else None
                if git_hasher is not None:
                    git_hasher.update(f'blob {fst.st_size}\0'.encode('ascii'))
                total = 0
                while True:
                    chunk = stream.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    total += len(chunk)
                    if expected_size is not None and total > expected_size:
                        raise ValueError(f'Pinned file size mismatch: {rel}')
                    if sha256_hasher is not None:
                        sha256_hasher.update(chunk)
                    if git_hasher is not None:
                        git_hasher.update(chunk)
        except OSError as exc:
            raise ValueError(f'Cannot read pinned file: {rel}') from exc

        if total != fst.st_size or (expected_size is not None and total != expected_size):
            raise ValueError(f'Pinned file size mismatch: {rel}')
        if sha256_hasher is not None and sha256_hasher.hexdigest() != expected_sha256:
            raise ValueError(f'Pinned file SHA-256 mismatch: {rel}')
        if git_hasher is not None and git_hasher.hexdigest() != expected_git_sha1:
            raise ValueError(f'Pinned file git-sha1 mismatch: {rel}')


def verify_file(root: Path, path: Path, size: int, sha256: str) -> bytes:
    """Verify a single pinned file under `root` without following links.
    Size is checked with `os.lstat` before opening; returns the exact bytes hashed."""
    expected_size = _validate_size(size, str(path))
    if not _is_hex(sha256, 64):
        raise ValueError('Invalid pinned SHA-256 digest.')
    expected_sha256 = sha256.lower()

    target, st, rel_str = _check_path_under_root(root, path)
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f'Pinned file is not a regular file: {rel_str}')
    if st.st_size != expected_size:
        raise ValueError(f'Pinned file size mismatch: {rel_str}')

    hasher = hashlib.sha256()
    chunks: list[bytes] = []
    total = 0
    try:
        with open(target, 'rb') as stream:
            fst = os.fstat(stream.fileno())
            if not stat.S_ISREG(fst.st_mode) or fst.st_size != expected_size:
                raise ValueError(f'Pinned file size mismatch: {rel_str}')
            while True:
                remaining = expected_size - total
                to_read = min(CHUNK_SIZE, remaining + 1)
                chunk = stream.read(to_read)
                if not chunk:
                    break
                total += len(chunk)
                if total > expected_size:
                    raise ValueError(f'Pinned file size mismatch: {rel_str}')
                hasher.update(chunk)
                chunks.append(chunk)
    except OSError as exc:
        raise ValueError(f'Cannot read pinned file: {rel_str}') from exc

    if total != expected_size:
        raise ValueError(f'Pinned file size mismatch: {rel_str}')
    if hasher.hexdigest() != expected_sha256:
        raise ValueError(f'Pinned file SHA-256 mismatch: {rel_str}')
    return chunks[0] if len(chunks) == 1 else b''.join(chunks)


def check_imports(folder: Path, names) -> None:
    """Refuse any already-loaded module matching `names` (or their submodules)
    whose `__file__` or `__path__` entries do not resolve inside `folder`."""
    resolved_folder = Path(folder).resolve()
    name_list = [str(name) for name in names]
    if any(not name for name in name_list):
        raise ValueError('Import binding name must not be empty.')
    name_set = set(name_list)
    prefixes = tuple(name + '.' for name in name_set)

    for mod_name, mod in list(sys.modules.items()):
        if mod_name not in name_set and not mod_name.startswith(prefixes):
            continue
        if mod is None:
            raise ValueError(f'Module is blocked in sys.modules: {mod_name}')
        mod_file = getattr(mod, '__file__', None)
        mod_path = getattr(mod, '__path__', None)
        if mod_file is None and mod_path is None:
            raise ValueError(f'Loaded module has no file or package path inside pinned folder: {mod_name}')
        if mod_file is not None:
            if (
                not isinstance(mod_file, (str, os.PathLike))
                or not Path(mod_file).resolve().is_relative_to(resolved_folder)
            ):
                raise ValueError(f'Loaded module is outside pinned folder: {mod_name}')
        if mod_path is not None:
            try:
                entries = list(mod_path)
            except TypeError as exc:
                raise ValueError(f'Loaded package has unreadable __path__: {mod_name}') from exc
            if not entries and mod_file is None:
                raise ValueError(f'Loaded package has empty __path__: {mod_name}')
            for entry in entries:
                if (
                    not isinstance(entry, (str, os.PathLike))
                    or not Path(entry).resolve().is_relative_to(resolved_folder)
                ):
                    raise ValueError(f'Loaded package path is outside pinned folder: {mod_name}')
