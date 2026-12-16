"""Tests for release build and QA script guards."""
import io
import tarfile
import tempfile
import re
import unittest
import warnings
import zipfile
from pathlib import Path

from test_release_safety import load_script, make_zip_bytes

ROOT = Path(__file__).resolve().parents[1]


def raw_zip(names, data=b'x'):
    """A ZIP holding exactly these member names (repeats and directory entries allowed)."""
    buf = io.BytesIO()
    with warnings.catch_warnings():
        warnings.simplefilter('ignore')
        with zipfile.ZipFile(buf, 'w') as archive:
            for name in names:
                info = zipfile.ZipInfo('placeholder')
                info.filename = name  # as given: ZipInfo() would turn a backslash into '/' on Windows
                archive.writestr(info, b'' if name.endswith('/') else data)
    return buf.getvalue()


BAD_NAMES = {
    'directory entry': ['popup.js', 'icons/'],
    'file and directory alike': ['popup.js', 'popup.js/'],
    'backslash': ['icons\\16.png'],
    'empty component': ['icons//16.png'],
    'dot component': ['./popup.js'],
    'dot-dot component': ['icons/../popup.js'],
    'case twins': ['popup.js', 'Popup.js'],
    'non-ASCII case twins': ['É.txt', 'é.txt'],
    'NFC twins': ['é.txt', 'é.txt'],
}


class MemberNamesTests(unittest.TestCase):
    def test_member_name_check(self):
        mod = load_script('verify-release.py')
        self.assertTrue(hasattr(mod, 'check_member_names'), 'verify-release has one member-name check')
        for label, names in BAD_NAMES.items():
            with self.subTest(case=label):
                with self.assertRaises(ValueError, msg=f'{label} must be refused'):
                    mod.check_member_names(names, 'test')
        mod.check_member_names(['manifest.json', 'icons/16.png', 'text/vi.js', 'été/café.txt', 'Read Me.md'], 'test')

    def test_extension_zip_refuses_bad_names(self):
        mod = load_script('verify-release.py')
        popup = b'console.log("popup");'
        for browser in ['chromium', 'firefox']:
            for label, names in BAD_NAMES.items():
                with self.subTest(browser=browser, case=label):
                    # The portable copy holds the very same names, so only the
                    # member-name check can refuse (not a mismatch of the two sets).
                    portable = raw_zip([f'Manga-Lens-Local/app/dist/{browser}/{name}' for name in names], popup)
                    with zipfile.ZipFile(io.BytesIO(portable)) as pzf, zipfile.ZipFile(io.BytesIO(raw_zip(names, popup))) as ezf:
                        with self.assertRaisesRegex(ValueError, 'bad member name|one name on Windows', msg=f'{browser} ZIP with {label} must be refused'):
                            mod.check_extension_copy(pzf, ezf, browser)
            portable = raw_zip([f'Manga-Lens-Local/app/dist/{browser}/popup.js'], popup)
            with zipfile.ZipFile(io.BytesIO(portable)) as pzf, zipfile.ZipFile(io.BytesIO(raw_zip(['popup.js'], popup))) as ezf:
                mod.check_extension_copy(pzf, ezf, browser)

    def test_portable_zip_is_checked_first(self):
        mod = load_script('verify-release.py')
        for label, names in BAD_NAMES.items():
            with self.subTest(case=label), tempfile.TemporaryDirectory() as folder:
                out = Path(folder)
                (out / 'manga-lens-local-windows-x64-9.9.9.zip').write_bytes(raw_zip([f'Manga-Lens-Local/{name}' for name in names]))
                with self.assertRaisesRegex(ValueError, 'bad member name|one name on Windows', msg=f'a portable ZIP with {label} must be refused'):
                    mod.verify(out, '9.9.9')

    def test_portable_zip_uses_the_same_check(self):
        text = (ROOT / 'scripts/verify-release.py').read_text(encoding='utf-8')
        verify = text[text.index('def verify('):]
        self.assertRegex(verify, r'check_member_names\(\s*raw_names\(archive\)', 'the portable ZIP names go through check_member_names')
        copy = text[text.index('def check_extension_copy('):text.index('def verify(')]
        self.assertRegex(copy, r'check_member_names\(\s*raw_names\(extension\)', 'the extension ZIP names go through check_member_names')


class DeviceNamesTests(unittest.TestCase):
    def test_spaces_before_the_extension(self):
        mod = load_script('release-source.py')
        for name in ['NUL .txt', 'con  .md', 'docs/Aux .tar.gz', 'COM1 .log', 'lpt¹ .txt', 'a/CONIN$ .x']:
            with self.subTest(name=name):
                with self.assertRaises(RuntimeError, msg=f'{name!r} must be refused'):
                    mod.check_windows_name(name)
        for name in ['CONSOLE.txt', 'nullable.js', 'auxiliary/readme.md', 'con-tent.md', 'docs/com10.txt']:
            with self.subTest(name=name):
                mod.check_windows_name(name)

    def test_through_extract_tar(self):
        mod = load_script('release-source.py')
        for name in ['docs/NUL .txt', 'NUL .dir/file.txt', 'a/b/Con .x']:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as folder:
                base = Path(folder)
                tar_path = base / 'export.tar'
                with tarfile.open(tar_path, 'w') as archive:
                    info = tarfile.TarInfo(name)
                    info.size = 4
                    archive.addfile(info, io.BytesIO(b'data'))
                with self.assertRaises(RuntimeError, msg=f'extract_tar refuses {name!r}'):
                    mod.extract_tar(tar_path, base / 'out')


class BuildLockTests(unittest.TestCase):
    def test_lock_released_in_finally(self):
        ps1 = (ROOT / 'scripts/build-windows-release.ps1').read_text(encoding='utf-8-sig')
        # The outer try opens right after the lock (only comments between), and
        # its finally, disposing of the lock, is the last block of the script.
        self.assertRegex(ps1, r"\[IO\.FileShare\]::None\) \}\ncatch \{[^\n]*\}\n(?:#[^\n]*\n)*try \{\n",
                         'the outer try opens right after the lock acquisition')
        final = ps1.rindex('} finally { $buildLock.Dispose() }')
        last_step = ps1.rindex('Move-Item -LiteralPath (Join-Path $staged $name)')
        self.assertGreater(final, last_step, 'the finally comes after the last build step')
        after = [line for line in ps1[final:].splitlines()[1:] if line.strip()]
        self.assertTrue(all(line.startswith('[pscustomobject]') for line in after), 'only the final report follows the finally')
        self.assertEqual(ps1.count('$buildLock.Dispose()'), 1, 'the lock is disposed of in one place')


class QaIdentityTests(unittest.TestCase):
    def test_harness_stops_on_a_failed_start(self):
        harness = (ROOT / 'tests/qa/harness.mjs').read_text(encoding='utf-8')
        app_run = harness[harness.index('const appRun'):harness.index('};', harness.index('const appRun')) + 2]
        catch = app_run[app_run.index('catch'):]
        self.assertRegex(catch[:400], r"if \(args\[0\] === 'start'\)[^\n]*throw", 'a failed start throws instead of returning a string')
        # Source-level: harness() starts a browser and the app; appRun is not exported.
        clear = re.search(r"if \(args\[0\] === 'start'\)[^\n]*delete process\.env\.MANGA_LENS_QA_PID", app_run)
        self.assertIsNotNone(clear, 'the PID of an earlier start is cleared before each start')
        self.assertLess(clear.start(), app_run.index('execFileSync('), 'the PID is cleared before app.ps1 runs')

    def test_app_ps1_needs_its_own_pid(self):
        app = (ROOT / 'tests/qa/app.ps1').read_text(encoding='utf-8-sig')
        code = '\n'.join(line.split('#', 1)[0] for line in app.splitlines())  # comments do not count
        window = code[code.index('function Window'):code.index('function Shown')]
        self.assertRegex(window, r'if \(-not \$env:MANGA_LENS_QA_PID\)\s*\{\s*throw', 'no PID, no window: never the first Manga Lens window')
        self.assertIn('ProcessId -eq [int]$env:MANGA_LENS_QA_PID', window, 'Window keeps only the started process')
        actions = ['pick', 'press', 'set', 'scroll', 'texts', 'wait', 'shot', 'close', 'choose']
        for action in actions:
            start = code.index(f"'{action}' {{")
            block = code[start:start + 400]
            self.assertIn('Window', block, f'{action} acts only on the window Window returns')
        start = code[code.index("'start' {"):code.index("'pick' {")]
        self.assertRegex(start, r'if \(-not \(Window\)\)\s*\{[\s\S]*?\bthrow\b', 'start throws when its own window did not appear')
        wait = code[code.index("'wait' {"):code.index("'shot' {")]
        loop = wait[wait.index('for ('):]
        self.assertIn('Shown', loop, 'wait checks the window on every poll')

    def test_readme_names_the_exceptions(self):
        readme = (ROOT / 'tests/qa/README.md').read_text(encoding='utf-8')
        self.assertRegex(readme, r'trừ `shot` và `close` báo lỗi', 'the README says every action but shot and close refuses a minimized window')


if __name__ == '__main__':
    unittest.main()
