"""Tests for release-source, write-zip, verify-release, publish-release, build wiring, and QA choose."""
import datetime
import importlib.util
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def load_script(name: str):
    path = ROOT / 'scripts' / name
    if not path.is_file():
        raise AssertionError(f'missing script: {path}')
    module_name = name.replace('-', '_').removesuffix('.py')
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None or spec.loader is None:
        raise AssertionError(f'cannot load spec for {path}')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def git_run(repo: Path, *args: str, text: bool = True):
    return subprocess.run(
        ['git', *args],
        cwd=repo,
        check=True,
        capture_output=True,
        text=text,
        encoding='utf-8' if text else None,
        timeout=60,
    )


def init_temp_repo(repo: Path) -> None:
    repo.mkdir(parents=True, exist_ok=True)
    git_run(repo, 'init')
    git_run(repo, 'config', 'user.name', 'Release Test')
    git_run(repo, 'config', 'user.email', 'release-test@example.com')
    (repo / '.gitignore').write_text('*.ignored\n', encoding='utf-8')
    (repo / 'README.md').write_text('# Temp Repo\n', encoding='utf-8')
    pkg = repo / 'pkg'
    pkg.mkdir()
    (pkg / 'mod.py').write_bytes(b'def hello():\n    return "world"\n')
    sub = pkg / 'sub'
    sub.mkdir()
    (sub / 'data.bin').write_bytes(b'\x00\x01\x02\r\n\xff')
    git_run(repo, 'add', '.')
    git_run(repo, 'commit', '-m', 'initial commit')


class ReleaseSourceTests(unittest.TestCase):
    def test_export_equals_commit(self):
        mod = load_script('release-source.py')
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            repo = base / 'repo'
            init_temp_repo(repo)
            (repo / 'untracked.txt').write_text('do not ship', encoding='utf-8')
            (repo / 'secret.ignored').write_text('ignored file', encoding='utf-8')
            untracked_dir = repo / 'untracked_dir'
            untracked_dir.mkdir()
            (untracked_dir / 'nested.txt').write_text('nested untracked', encoding='utf-8')

            out = base / 'out'
            result = mod.export(repo, out)
            self.assertIsInstance(result, dict, 'export() must return a dict')

            expected_commit = git_run(repo, 'rev-parse', 'HEAD').stdout.strip()
            expected_time = git_run(repo, 'show', '-s', '--format=%cI', 'HEAD').stdout.strip()
            self.assertEqual(result.get('commit'), expected_commit, 'returned commit must match HEAD')
            self.assertEqual(result.get('time'), expected_time, 'returned time must match git %cI HEAD')

            ls_raw = git_run(repo, 'ls-files', '-z', text=False).stdout
            expected_files = {item.decode('utf-8') for item in ls_raw.split(b'\x00') if item}
            exported_files = {
                p.relative_to(out).as_posix()
                for p in out.rglob('*')
                if p.is_file() or p.is_symlink()
            }
            self.assertEqual(exported_files, expected_files, 'exported relative paths must equal git ls-files')

            for rel in expected_files:
                expected_bytes = git_run(repo, 'show', f'HEAD:{rel}', text=False).stdout
                actual_bytes = (out / rel).read_bytes()
                self.assertEqual(actual_bytes, expected_bytes, f'exported bytes mismatch for {rel}')

    def test_export_refusals(self):
        mod = load_script('release-source.py')
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            repo = base / 'repo'
            init_temp_repo(repo)

            out_existing = base / 'out_existing'
            out_existing.mkdir()
            (out_existing / 'keep.txt').write_bytes(b'untouched')
            with self.assertRaises((SystemExit, RuntimeError), msg='existing out must be refused'):
                mod.export(repo, out_existing)
            self.assertEqual((out_existing / 'keep.txt').read_bytes(), b'untouched', 'existing out content must be untouched')
            self.assertEqual([p.name for p in out_existing.iterdir()], ['keep.txt'], 'existing out must have no new entries')

            (repo / 'pkg/mod.py').write_bytes(b'dirty = True\n')
            out_dirty = base / 'out_dirty'
            with self.assertRaises((SystemExit, RuntimeError), msg='dirty tracked file must be refused'):
                mod.export(repo, out_dirty)
            self.assertTrue(
                not out_dirty.exists() or not any(out_dirty.iterdir()),
                'out must not exist or must be empty after dirty refusal',
            )

    def test_hostile_tar(self):
        mod = load_script('release-source.py')
        cases = [
            ('abs_unix', '/abs.txt', tarfile.REGTYPE, None),
            ('abs_win', 'C:/abs.txt', tarfile.REGTYPE, None),
            ('dotdot_top', '../escape.txt', tarfile.REGTYPE, None),
            ('dotdot_nested', 'a/../../escape.txt', tarfile.REGTYPE, None),
            ('symlink', 'sym', tarfile.SYMTYPE, 'target'),
            ('hardlink', 'lnk', tarfile.LNKTYPE, 'target'),
            ('fifo', 'pipe', tarfile.FIFOTYPE, None),
        ]
        for label, member_name, kind, linkname in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as folder:
                base = Path(folder)
                tar_path = base / f'{label}.tar'
                out = base / 'out'
                out.mkdir()
                with tarfile.open(tar_path, 'w') as tf:
                    info = tarfile.TarInfo(member_name)
                    info.type = kind
                    if linkname is not None:
                        info.linkname = linkname
                    if kind == tarfile.REGTYPE:
                        payload = b'hostile'
                        info.size = len(payload)
                        tf.addfile(info, io.BytesIO(payload))
                    else:
                        tf.addfile(info)

                before = {p.name for p in base.iterdir()}
                with self.assertRaises(Exception, msg=f'hostile tar ({label}) must raise'):
                    mod.extract_tar(tar_path, out)
                after = {p.name for p in base.iterdir()}
                self.assertEqual(after, before, f'hostile tar ({label}) must not write outside out')

        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            tar_path = base / 'normal.tar'
            out = base / 'out'
            out.mkdir()
            with tarfile.open(tar_path, 'w') as tf:
                info = tarfile.TarInfo('a/b.txt')
                payload = b'ok-content'
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
            mod.extract_tar(tar_path, out)
            self.assertEqual((out / 'a/b.txt').read_bytes(), b'ok-content', 'normal tar must extract a/b.txt')

    def test_export_cli(self):
        script = ROOT / 'scripts/release-source.py'
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            repo = base / 'repo'
            init_temp_repo(repo)
            out = base / 'out'
            res = subprocess.run(
                [sys.executable, str(script), 'export', '--repo', str(repo), '--out', str(out)],
                capture_output=True,
                text=True,
                encoding='utf-8',
                timeout=60,
            )
            self.assertEqual(res.returncode, 0, f'CLI export must exit 0: {res.stderr}')
            lines = [line for line in res.stdout.splitlines() if line.strip()]
            self.assertEqual(len(lines), 1, f'CLI must print one JSON line, got: {res.stdout!r}')
            payload = json.loads(lines[0])
            self.assertIn('commit', payload, 'CLI JSON must contain commit')
            self.assertIn('time', payload, 'CLI JSON must contain time')

            (repo / 'README.md').write_text('dirty\n', encoding='utf-8')
            dirty_out = base / 'dirty_out'
            res_dirty = subprocess.run(
                [sys.executable, str(script), 'export', '--repo', str(repo), '--out', str(dirty_out)],
                capture_output=True,
                text=True,
                encoding='utf-8',
                timeout=60,
            )
            self.assertNotEqual(res_dirty.returncode, 0, 'CLI export on dirty repo must exit non-zero')


class WriteZipTests(unittest.TestCase):
    def test_same_input_same_bytes(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, 1, 2, 35, tzinfo=datetime.timezone(datetime.timedelta(hours=7)))
        utc_when = when.astimezone(datetime.timezone.utc)
        expected_dt = (
            utc_when.year,
            utc_when.month,
            utc_when.day,
            utc_when.hour,
            utc_when.minute,
            utc_when.second - (utc_when.second % 2),
        )
        prefix = 'Manga-Lens-Local/'

        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            (src / 'b_dir').mkdir(parents=True)
            (src / 'a_dir').mkdir(parents=True)
            files = [
                src / 'b_dir/file1.txt',
                src / 'a_dir/z.txt',
                src / 'a_dir/a.txt',
            ]
            for idx, path in enumerate(files):
                path.write_bytes(f'content-{idx}\n'.encode('utf-8'))

            zip1 = base / 'one.zip'
            zip2 = base / 'two.zip'
            mod.write_zip(src, zip1, prefix, when)

            for idx, path in enumerate(files):
                ts = 1700000000 + (idx + 1) * 1000
                os.utime(path, (ts, ts))

            mod.write_zip(src, zip2, prefix, when)
            self.assertEqual(zip1.read_bytes(), zip2.read_bytes(), 'zips with different mtimes must be byte-identical')

            with zipfile.ZipFile(zip1, 'r') as zf:
                infos = zf.infolist()
                names = [info.filename for info in infos]
                expected_names = sorted([
                    f'{prefix}a_dir/a.txt',
                    f'{prefix}a_dir/z.txt',
                    f'{prefix}b_dir/file1.txt',
                ])
                self.assertEqual(names, expected_names, 'entries must use prefix + posix path sorted ordinally')
                for info in infos:
                    self.assertEqual(info.date_time, expected_dt, f'date_time mismatch for {info.filename}')
                    self.assertEqual(info.compress_type, zipfile.ZIP_DEFLATED, f'{info.filename} must be deflated')

    def test_never_overwrites(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, 0, 0, 0, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            src.mkdir()
            (src / 'file.txt').write_bytes(b'new-data')
            dest = base / 'release.zip'
            dest.write_bytes(b'old-zip-bytes')

            mod.write_zip(src, dest, 'P/', when)

            prevs = list(base.glob(dest.name + '.previous-*'))
            self.assertEqual(len(prevs), 1, f'expected one .previous-* sibling, got {prevs}')
            self.assertEqual(prevs[0].read_bytes(), b'old-zip-bytes', 'previous sibling must keep old bytes')
            self.assertTrue(dest.is_file(), 'dest must exist after write_zip')
            self.assertNotEqual(dest.read_bytes(), b'old-zip-bytes', 'dest must hold the new zip')
            with zipfile.ZipFile(dest, 'r') as zf:
                self.assertEqual(zf.namelist(), ['P/file.txt'], 'dest must be a valid zip with new entry')
            partials = list(base.glob('*.partial'))
            self.assertEqual(partials, [], f'no *.partial file may remain, found {partials}')

    def test_only_regular_files(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, 0, 0, 0, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            src.mkdir()
            target = base / 'outside.txt'
            target.write_text('outside', encoding='utf-8')
            try:
                os.symlink(target, src / 'link.txt')
            except OSError as exc:
                self.skipTest(f'symlink unavailable in test environment: {exc}')

            dest = base / 'out.zip'
            with self.assertRaises(Exception, msg='symlink in source must make write_zip raise'):
                mod.write_zip(src, dest, 'P/', when)
            self.assertFalse(dest.exists(), 'dest must not exist when write_zip raises')
            self.assertEqual(list(base.glob('*.partial')), [], 'no *.partial file may remain when write_zip raises')

    @unittest.skipUnless(sys.platform == 'win32', 'Windows junction test requires win32')
    def test_refuses_windows_junction(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            (src / 'a').mkdir(parents=True)
            (src / 'a' / 'f.txt').write_text('ok', encoding='utf-8')
            target = base / 'target'
            target.mkdir()
            (target / 's.txt').write_text('secret', encoding='utf-8')

            try:
                subprocess.run(
                    ['cmd', '/c', 'mklink', '/J', str(src / 'link'), str(target)],
                    check=True,
                    capture_output=True,
                    timeout=30,
                )
                dest = base / 'out.zip'
                with self.assertRaises(Exception, msg='directory junction in source must make write_zip raise'):
                    mod.write_zip(src, dest, 'P/', when)
                self.assertFalse(dest.exists(), 'dest must not exist when write_zip raises')
                self.assertEqual(
                    list(base.glob('*.partial')),
                    [],
                    'no *.partial file may remain when write_zip raises',
                )
            finally:
                if os.path.lexists(src / 'link'):
                    os.rmdir(src / 'link')

    def test_no_partial_left_when_writing_fails(self):
        import pathlib
        import unittest.mock

        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, 0, 0, 0, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            src.mkdir()
            (src / 'a.txt').write_bytes(b'alpha')
            (src / 'b.txt').write_bytes(b'bravo')
            (src / 'c.txt').write_bytes(b'charlie')
            dest = base / 'out.zip'

            real_open = pathlib.Path.open

            def failing_open(self_path, mode='r', *args, **kwargs):
                if self_path.name == 'b.txt' and mode == 'rb':
                    raise OSError('disk read failed')
                return real_open(self_path, mode, *args, **kwargs)

            with unittest.mock.patch.object(pathlib.Path, 'open', failing_open):
                with self.assertRaises(OSError, msg='OSError from reading source file must propagate') as ctx:
                    mod.write_zip(src, dest, 'P/', when)
            self.assertIn('disk read failed', str(ctx.exception), 'propagated OSError must keep original message')
            self.assertFalse(dest.exists(), 'dest must not exist when write_zip fails')
            self.assertFalse(
                dest.with_name(dest.name + '.partial').exists(),
                'dest.name + ".partial" must not exist when write_zip fails',
            )
            self.assertEqual(
                list(base.glob('*.partial')),
                [],
                'no *.partial file may remain in dest folder when write_zip fails',
            )


class PublishAndVerifyTests(unittest.TestCase):
    def test_release_assets_order(self):
        mod = load_script('verify-release.py')
        got = mod.release_assets(Path('out'), '9.9.9')
        expected = [
            Path('out') / 'manga-lens-local-windows-x64-9.9.9.zip',
            Path('out') / 'manga-lens-chromium-9.9.9.zip',
            Path('out') / 'manga-lens-firefox-9.9.9.zip',
            Path('out') / 'SHA256SUMS-9.9.9.txt',
        ]
        self.assertEqual(got, expected, 'release_assets must return the four paths in exact order')

    def test_refuse_optimize_flag(self):
        for name in ('verify-release.py', 'publish-release.py'):
            with self.subTest(script=name):
                res = subprocess.run(
                    [sys.executable, '-O', str(ROOT / 'scripts' / name), '--help'],
                    capture_output=True,
                    text=True,
                    encoding='utf-8',
                    timeout=30,
                )
                self.assertNotEqual(res.returncode, 0, f'{name} under -O must exit non-zero')
                combined = (res.stdout or '') + (res.stderr or '')
                self.assertIn('-O', combined, f'{name} output under -O must mention -O')

    def test_publish_release_uses_release_assets_after_verify(self):
        text = (ROOT / 'scripts/publish-release.py').read_text(encoding='utf-8')
        self.assertIn('release_assets(', text, 'publish-release.py must call release_assets(')
        self.assertNotRegex(text, r'verify\([^)]*\)\s*\+', 'publish-release.py must not concatenate verify(...)')
        # The four files are copied first, the copy is verified,
        # and the bytes uploaded are read once from that verified copy.
        main = text.partition('def main():')[2]
        self.assertTrue(main, 'publish-release.py must define main()')
        verify_pos = main.find('verify(folder')
        payloads_pos = main.find('payloads=')
        upload_pos = main.find('api(url,')
        self.assertNotEqual(verify_pos, -1, 'main() must verify the snapshot folder')
        self.assertLess(verify_pos, payloads_pos, 'the snapshot is verified before its bytes are read')
        self.assertLess(verify_pos, upload_pos, 'the snapshot is verified before any upload')
        self.assertIn('data=payloads[', main[upload_pos:], 'the upload sends the verified bytes')
        self.assertNotIn('file.read_bytes()', main[upload_pos:], 'the upload never reads a file again')


class BuildAndQaWiringTests(unittest.TestCase):
    def test_build_script_wiring(self):
        ps1 = (ROOT / 'scripts/build-windows-release.ps1').read_text(encoding='utf-8')
        self.assertIn('release-source.py', ps1, 'build-windows-release.ps1 must call release-source.py')
        self.assertIn('export', ps1, 'build-windows-release.ps1 must pass export to release-source.py')
        self.assertIn('release-src', ps1, 'build-windows-release.ps1 must export to an out path ending in release-src')
        self.assertIn('write-zip.py', ps1, 'build-windows-release.ps1 must call write-zip.py')
        self.assertIn('link-arg=/Brepro', ps1, 'build-windows-release.ps1 must pass link-arg=/Brepro to cargo')
        self.assertIn('windowsSdk', ps1, 'build-windows-release.ps1 must use windowsSdk from runtime lock')
        self.assertIn('rc.exe', ps1, 'build-windows-release.ps1 must pick rc.exe')
        self.assertNotIn("Join-Path $root 'reader'", ps1, "build-windows-release.ps1 must not use Join-Path $root 'reader'")
        self.assertNotIn('Join-Path $root "reader"', ps1, 'build-windows-release.ps1 must not use Join-Path $root "reader"')

        lock = json.loads((ROOT / 'packaging/runtime-lock.json').read_text(encoding='utf-8'))
        self.assertEqual(lock.get('windowsSdk'), '10.0.26100.0', 'runtime-lock.json must have windowsSdk 10.0.26100.0')

    def test_qa_choose_uses_expand_collapse_pattern(self):
        qa = (ROOT / 'tests/qa/app.ps1').read_text(encoding='utf-8')
        self.assertIn('ExpandCollapsePattern', qa, 'tests/qa/app.ps1 choose action must use ExpandCollapsePattern')
