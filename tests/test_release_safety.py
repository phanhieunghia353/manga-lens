"""Tests for release scripts, build wiring, and QA safety checks."""
import datetime
import inspect
import io
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest
import unittest.mock
import warnings
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def load_script(name: str):
    path = ROOT / 'scripts' / name
    if not path.is_file():
        raise AssertionError(f'missing script: {path}')
    module_name = name.replace('-', '_').removesuffix('.py')
    import importlib.util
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


def make_tar(tar_path: Path, member_names: list[str], payload: bytes = b'data') -> None:
    with tarfile.open(tar_path, 'w') as tf:
        for name in member_names:
            info = tarfile.TarInfo(name)
            info.type = tarfile.REGTYPE
            info.size = len(payload)
            tf.addfile(info, io.BytesIO(payload))


def make_zip_bytes(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, 'w') as zf:
        for name, data in entries.items():
            zf.writestr(name, data)
    return buf.getvalue()


class ReleaseSourceSafetyTests(unittest.TestCase):
    def test_hostile_names_in_tar(self):
        mod = load_script('release-source.py')
        hostile_cases = [
            ('case_twins', ['a/Readme.txt', 'a/README.txt']),
            ('con', ['CON']),
            ('nul_nested', ['docs/nul.txt']),
            ('com1_ext', ['COM1.log']),
            ('lpt9', ['lpt9']),
            ('aux_ext', ['aux.json']),
            ('trailing_dot', ['dir/name.']),
            ('trailing_space', ['dir/name ']),
            ('too_long_201', ['a/' + 'b' * 199]),
            ('com_superscript', ['docs/COM\u00b9.txt']),
            ('lpt_superscript', ['LPT\u00b3']),
            ('conin', ['CONIN$']),
            ('conout_ext', ['x/conout$.log']),
        ]
        for label, names in hostile_cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as folder:
                base = Path(folder)
                tar_path = base / f'{label}.tar'
                out = base / 'out'
                out.mkdir()
                make_tar(tar_path, names)
                with self.assertRaises(Exception, msg=f'hostile tar ({label}) must make extract_tar raise'):
                    mod.extract_tar(tar_path, out)
                self.assertTrue(
                    not out.exists() or not any(out.iterdir()),
                    f'hostile tar ({label}) must write nothing into out',
                )

        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            tar_path = base / 'normal.tar'
            out = base / 'out'
            out.mkdir()
            make_tar(tar_path, ['a/b.txt', 'a/c/d.txt'], payload=b'ok')
            mod.extract_tar(tar_path, out)
            self.assertEqual((out / 'a/b.txt').read_bytes(), b'ok', 'normal tar must extract a/b.txt')
            self.assertEqual((out / 'a/c/d.txt').read_bytes(), b'ok', 'normal tar must extract a/c/d.txt')

    def test_export_binds_one_commit(self):
        mod = load_script('release-source.py')
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            repo = base / 'repo'
            init_temp_repo(repo)
            out = base / 'out'
            result = mod.export(repo, out)
            expected_commit = git_run(repo, 'rev-parse', 'HEAD').stdout.strip()
            self.assertEqual(result.get('commit'), expected_commit, 'export on clean repo must return HEAD commit')

            (repo / 'README.md').write_text('dirty\n', encoding='utf-8')
            dirty_out = base / 'dirty_out'
            with self.assertRaises((SystemExit, RuntimeError), msg='export must refuse a dirty repo'):
                mod.export(repo, dirty_out)

        source = inspect.getsource(mod.export)
        rev_pos = source.find('rev-parse')
        status_pos = source.find('status')
        self.assertNotEqual(rev_pos, -1, 'export must call rev-parse')
        self.assertNotEqual(status_pos, -1, 'export must check status')
        self.assertLess(rev_pos, status_pos, 'export must resolve rev-parse before checking status')


class WriteZipSafetyTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == 'win32', 'Windows junction test requires win32')
    def test_refuses_junction_as_source_root(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            real = base / 'real'
            real.mkdir()
            (real / 'file.txt').write_text('hello', encoding='utf-8')
            link = base / 'link'
            subprocess.run(
                ['cmd', '/c', 'mklink', '/J', str(link), str(real)],
                check=True,
                capture_output=True,
                timeout=30,
            )
            try:
                dest = base / 'out.zip'
                with self.assertRaises(Exception, msg='write_zip must refuse a junction as source root'):
                    mod.write_zip(link, dest, '', when)
                self.assertFalse(dest.exists(), 'dest must not exist when source root is a junction')
                self.assertEqual(
                    list(base.glob('*.partial')),
                    [],
                    'no *.partial may remain when source root is a junction',
                )
            finally:
                if os.path.lexists(link):
                    os.rmdir(link)

    def test_stops_on_walk_error(self):
        mod = load_script('write-zip.py')
        when = datetime.datetime(2026, 12, 11, tzinfo=datetime.timezone.utc)
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            src.mkdir()
            (src / 'file.txt').write_text('hello', encoding='utf-8')
            dest = base / 'out.zip'

            def failing_walk(top, *args, **kwargs):
                onerror = kwargs.get('onerror')
                if onerror is not None:
                    onerror(OSError('denied'))
                return iter(())

            with unittest.mock.patch.object(mod.os, 'walk', failing_walk):
                with self.assertRaises(Exception, msg='write_zip must raise when os.walk reports an error'):
                    mod.write_zip(src, dest, '', when)
            self.assertFalse(dest.exists(), 'dest must not exist after os.walk error')
            self.assertEqual(
                list(base.glob('*.partial')),
                [],
                'no *.partial may remain after os.walk error',
            )


class VerifyAndPublishSafetyTests(unittest.TestCase):
    def test_check_sums(self):
        mod = load_script('verify-release.py')
        version = '0.25.25'
        n1 = f'manga-lens-local-windows-x64-{version}.zip'
        n2 = f'manga-lens-chromium-{version}.zip'
        n3 = f'manga-lens-firefox-{version}.zip'
        d1, d2, d3 = 'a' * 64, 'b' * 64, 'c' * 64
        valid = [f'{d1}  {n1}', f'{d2}  {n2}', f'{d3}  {n3}']

        got = mod.check_sums(valid, version)
        self.assertEqual(got, {n1: d1, n2: d2, n3: d3}, 'check_sums must return {zip_name: sha256} for valid lines')

        bad_cases = [
            ('missing_zip', [f'{d1}  {n1}', f'{d2}  {n2}']),
            ('duplicate_line', [f'{d1}  {n1}', f'{d2}  {n2}', f'{d3}  {n3}', f'{d1}  {n1}']),
            ('extra_name', [f'{d1}  {n1}', f'{d2}  {n2}', f'{d3}  {n3}', f'{"d" * 64}  extra.zip']),
            ('short_digest', [f'{"a" * 63}  {n1}', f'{d2}  {n2}', f'{d3}  {n3}']),
            ('non_hex_digest', [f'{"g" * 64}  {n1}', f'{d2}  {n2}', f'{d3}  {n3}']),
            ('crlf_hiding_name', [f'{d1}  {n1}\r', f'{d2}  {n2}', f'{d3}  {n3}']),
        ]
        for label, lines in bad_cases:
            with self.subTest(case=label):
                with self.assertRaises(
                    (AssertionError, ValueError),
                    msg=f'check_sums must raise AssertionError or ValueError for {label}',
                ):
                    mod.check_sums(lines, version)

    def test_check_extension_copy(self):
        mod = load_script('verify-release.py')
        manifest = b'{"manifest_version":3,"version":"0.25.25"}'
        popup = b'console.log("popup");'
        portable_bytes = make_zip_bytes({
            'Manga-Lens-Local/app/dist/chromium/manifest.json': manifest,
            'Manga-Lens-Local/app/dist/chromium/popup.js': popup,
        })
        ext_ok = make_zip_bytes({
            'manifest.json': manifest,
            'popup.js': popup,
        })
        with zipfile.ZipFile(io.BytesIO(portable_bytes), 'r') as pzf, \
             zipfile.ZipFile(io.BytesIO(ext_ok), 'r') as ezf:
            mod.check_extension_copy(pzf, ezf, 'chromium')

        bad_cases = [
            ('changed_byte', {'manifest.json': manifest, 'popup.js': b'console.log("changed");'}),
            ('missing_file', {'manifest.json': manifest}),
            ('extra_file', {'manifest.json': manifest, 'popup.js': popup, 'extra.js': b'x'}),
        ]
        for label, ext_entries in bad_cases:
            with self.subTest(case=label):
                ext_bad = make_zip_bytes(ext_entries)
                with zipfile.ZipFile(io.BytesIO(portable_bytes), 'r') as pzf, \
                     zipfile.ZipFile(io.BytesIO(ext_bad), 'r') as ezf:
                    with self.assertRaises(
                        Exception,
                        msg=f'check_extension_copy must raise for {label}',
                    ):
                        mod.check_extension_copy(pzf, ezf, 'chromium')

    def test_snapshot_and_refuse_extra_assets(self):
        mod = load_script('publish-release.py')
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            src = base / 'src'
            snap = base / 'snap'
            src.mkdir()
            snap.mkdir()
            f1 = src / 'a.zip'
            f2 = src / 'b.txt'
            f1.write_bytes(b'original-a')
            f2.write_bytes(b'original-b')

            copies = mod.snapshot([f1, f2], snap)
            self.assertEqual(len(copies), 2, 'snapshot must return one copy per input file')
            self.assertEqual([c.name for c in copies], ['a.zip', 'b.txt'], 'snapshot must preserve order and names')

            f1.write_bytes(b'mutated-a')
            f2.write_bytes(b'mutated-b')
            self.assertEqual(copies[0].read_bytes(), b'original-a', 'snapshot copy must keep original bytes of f1')
            self.assertEqual(copies[1].read_bytes(), b'original-b', 'snapshot copy must keep original bytes of f2')

        with self.assertRaises(RuntimeError, msg='refuse_extra_assets must raise RuntimeError on unexpected asset'):
            mod.refuse_extra_assets(['a.zip', 'x.txt'], ['a.zip', 'b.zip'])
        mod.refuse_extra_assets(['a.zip'], ['a.zip', 'b.zip'])
        mod.refuse_extra_assets([], ['a.zip', 'b.zip'])


class ZipAndPublishEdgeCaseTests(unittest.TestCase):
    """Tests for duplicate zip entries and release script edge cases."""

    def test_extension_zip_with_a_repeated_entry_is_refused(self):
        mod = load_script('verify-release.py')
        popup = b'console.log("popup");'
        portable = make_zip_bytes({'Manga-Lens-Local/app/dist/chromium/popup.js': popup})
        buf = io.BytesIO()
        with warnings.catch_warnings():
            warnings.simplefilter('ignore')  # zipfile warns about the duplicate name on purpose
            with zipfile.ZipFile(buf, 'w') as zf:
                zf.writestr('popup.js', b'evil bytes hidden behind the same name')
                zf.writestr('popup.js', popup)
        with zipfile.ZipFile(io.BytesIO(portable)) as pzf, zipfile.ZipFile(io.BytesIO(buf.getvalue())) as ezf:
            with self.assertRaises(Exception, msg='a repeated entry in the extension ZIP must be refused'):
                mod.check_extension_copy(pzf, ezf, 'chromium')
        case_twins = make_zip_bytes({'popup.js': popup, 'Popup.js': popup})
        with zipfile.ZipFile(io.BytesIO(portable)) as pzf, zipfile.ZipFile(io.BytesIO(case_twins)) as ezf:
            with self.assertRaises(Exception, msg='case twins in the extension ZIP must be refused'):
                mod.check_extension_copy(pzf, ezf, 'chromium')

    def test_publish_checks_the_draft_again_right_before_publishing(self):
        text = (ROOT / 'scripts/publish-release.py').read_text(encoding='utf-8')
        main = text.partition('def main():')[2]
        upload = main.find('api(url,')
        publish = main.find("'PATCH',{'draft':False")
        self.assertNotEqual(publish, -1, 'publish-release must publish with a PATCH')
        between = main[upload:publish]
        self.assertIn('/assets', between, 'the asset list is read again after the uploads')
        self.assertIn('refuse_extra_assets(', between, 'extra assets are refused right before publishing')
        self.assertIn("'digest'", between, 'every digest is checked again right before publishing')

    def test_qa_acts_only_on_the_app_it_started(self):
        harness = (ROOT / 'tests/qa/harness.mjs').read_text(encoding='utf-8')
        app_run = harness[harness.find('const appRun'):harness.find('const appRun') + 1200]
        self.assertIn("args[0] === 'start'", app_run, 'every start records the PID')
        self.assertIn('process.env.MANGA_LENS_QA_PID', app_run, 'the PID goes to every later app.ps1 call')
        app_ps1 = (ROOT / 'tests/qa/app.ps1').read_text(encoding='utf-8')
        window = app_ps1[app_ps1.find('function Window'):app_ps1.find('function All')]
        self.assertIn('ProcessId', window, 'Window keeps only the window of the started process')
        self.assertIn('MANGA_LENS_QA_PID', window, 'Window uses the PID the harness passes')
        start = app_ps1[app_ps1.find("'start' {"):app_ps1.find("'start' {") + 500]
        self.assertLess(start.find('MANGA_LENS_QA_PID'), start.find('(Window)'), 'start waits for its own process window')


class StaticWiringSafetyTests(unittest.TestCase):
    def test_static_wiring(self):
        ps1 = (ROOT / 'scripts/build-windows-release.ps1').read_text(encoding='utf-8')
        self.assertIn('release-src.lock', ps1, 'build-windows-release.ps1 must open release-src.lock')
        self.assertRegex(
            ps1,
            r'(?:\[(?:System\.)?IO\.FileShare\]::None|,\s*[\'"]None[\'"]\s*\))',
            'build-windows-release.ps1 must open release-src.lock with FileShare None',
        )

        lines = ps1.splitlines()
        for cmd in ('git status', 'git rev-parse', 'rustc -V', 'cargo -V', 'node -v'):
            matches = [idx for idx, line in enumerate(lines) if cmd in line]
            self.assertTrue(matches, f'build-windows-release.ps1 must invoke {cmd!r}')
            for idx in matches:
                tail = lines[idx][lines[idx].index(cmd) + len(cmd):]
                window = '\n'.join([tail] + lines[idx + 1:idx + 4])
                self.assertIn(
                    '$LASTEXITCODE',
                    window,
                    f'{cmd!r} at line {idx + 1} must be followed within 3 lines by a $LASTEXITCODE check',
                )
                before_check = window.split('$LASTEXITCODE', 1)[0]
                self.assertNotIn(
                    '& ',
                    before_check,
                    f'{cmd!r} at line {idx + 1} must check $LASTEXITCODE before the next native call',
                )

        self.assertRegex(
            ps1,
            r'\$sourcePackage\.release\.channel',
            'build-windows-release.ps1 must read and compare channel from exported package.json',
        )
        self.assertRegex(
            ps1,
            r'\$sourcePackage\.release\.iteration',
            'build-windows-release.ps1 must read and compare iteration from exported package.json',
        )

        verify_pos = ps1.find('verify-release.py')
        move_match = re.search(r'Move-Item[^\r\n]*\$Output', ps1)
        self.assertNotEqual(verify_pos, -1, 'build-windows-release.ps1 must run verify-release.py')
        self.assertIsNotNone(move_match, 'build-windows-release.ps1 must Move-Item verified outputs into $Output')
        self.assertLess(
            verify_pos,
            move_match.start(),
            'build-windows-release.ps1 must run verify-release.py BEFORE Move-Item into $Output',
        )
        self.assertNotRegex(
            ps1,
            r'verify-release\.py[^\r\n]*--output\s+\$Output\b',
            'verify-release.py must run on a folder inside $stage, not directly on $Output',
        )

        pub = (ROOT / 'scripts/publish-release.py').read_text(encoding='utf-8')
        self.assertIn('snapshot(', pub, 'publish-release.py must call snapshot(')
        self.assertIn('refuse_extra_assets(', pub, 'publish-release.py must call refuse_extra_assets(')
        self.assertLess(
            pub.find('snapshot('),
            pub.find('read_bytes()'),
            'publish-release.py must upload read_bytes() of snapshot copies, not args.output files',
        )

        harness = (ROOT / 'tests/qa/harness.mjs').read_text(encoding='utf-8')
        self.assertRegex(
            harness,
            r'execFileSync\([^;]*app\.ps1[^;]*timeout\s*:',
            'tests/qa/harness.mjs must pass a timeout option to execFileSync for app.ps1',
        )

        app_ps1 = (ROOT / 'tests/qa/app.ps1').read_text(encoding='utf-8')
        choose_match = re.search(r"'choose'\s*\{(.*?)default\s*\{", app_ps1, re.DOTALL)
        self.assertIsNotNone(choose_match, 'tests/qa/app.ps1 must define choose action')
        choose_body = choose_match.group(1)
        self.assertRegex(
            choose_body,
            r'(?is)(?:\.Count\s*-gt\s*1|more than one|multiple).*throw|throw.*(?:more than one|multiple)',
            'tests/qa/app.ps1 choose must throw when more than one visible list item matches',
        )


if __name__ == '__main__':
    unittest.main()
