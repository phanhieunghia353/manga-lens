"""Release ZIP member checks (names, kinds, policy, extension files) and the icon packer's PNG check."""
import importlib.util
import os
import shutil
import stat
import struct
import subprocess
import tempfile
import unittest
import zipfile
import zlib
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
PNG_SIGNATURE = b'\x89PNG\r\n\x1a\n'


def load_verify_release():
    path = ROOT / 'scripts' / 'verify-release.py'
    if not path.is_file():
        raise AssertionError(f'missing script: {path}')
    spec = importlib.util.spec_from_file_location('verify_release', path)
    if spec is None or spec.loader is None:
        raise AssertionError(f'cannot load spec for {path}')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack('>I', len(data)) + chunk_type + data + struct.pack('>I', crc)


def build_ihdr_only_png(width: int = 64, height: int = 64) -> bytes:
    ihdr_data = struct.pack('>IIBBBBB', width, height, 8, 6, 0, 0, 0)
    return PNG_SIGNATURE + png_chunk(b'IHDR', ihdr_data)


def build_valid_png(width: int = 64, height: int = 64) -> bytes:
    ihdr_data = struct.pack('>IIBBBBB', width, height, 8, 6, 0, 0, 0)
    row = b'\x00' + b'\xff\x00\x00\xff' * width
    idat_data = zlib.compress(row * height)
    return (
        PNG_SIGNATURE
        + png_chunk(b'IHDR', ihdr_data)
        + png_chunk(b'IDAT', idat_data)
        + png_chunk(b'IEND', b'')
    )


class MemberNameLengthTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_refuses_component_longer_than_255_chars(self):
        too_long = 'a' * 256
        for name in [
            f'Manga-Lens-Local/{too_long}',
            f'Manga-Lens-Local/{too_long}/file.txt',
        ]:
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    self.mod.check_member_names([name], 'test')

    def test_accepts_component_of_255_chars(self):
        max_len = 'a' * 255
        self.mod.check_member_names(
            [
                f'Manga-Lens-Local/{max_len}',
                f'Manga-Lens-Local/{"b" * 255}/file.txt',
            ],
            'test',
        )


class MemberKindsTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_refuses_symlink_mode(self):
        info = zipfile.ZipInfo('Manga-Lens-Local/app/link')
        info.external_attr = (stat.S_IFLNK | 0o777) << 16
        with self.assertRaises(ValueError):
            self.mod.check_member_kinds([info], 'test')

    def test_refuses_directory_mode(self):
        info = zipfile.ZipInfo('Manga-Lens-Local/app/dir_entry')
        info.external_attr = (stat.S_IFDIR | 0o755) << 16
        with self.assertRaises(ValueError):
            self.mod.check_member_kinds([info], 'test')

    def test_refuses_directory_name_ending_in_slash(self):
        info = zipfile.ZipInfo('Manga-Lens-Local/app/dir/')
        info.external_attr = 0
        with self.assertRaises(ValueError):
            self.mod.check_member_kinds([info], 'test')

    def test_accepts_regular_file_and_zero_external_attr(self):
        reg = zipfile.ZipInfo('Manga-Lens-Local/app/file.txt')
        reg.external_attr = (stat.S_IFREG | 0o644) << 16
        zero = zipfile.ZipInfo('Manga-Lens-Local/app/other.txt')
        zero.external_attr = 0
        self.mod.check_member_kinds([reg, zero], 'test')


class MemberPolicyTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_refuses_forbidden_members_case_insensitively(self):
        refused = [
            'Manga-Lens-Local/app/.ENV',
            'Manga-Lens-Local/app/.env',
            'Manga-Lens-Local/app/Preferences-V2.json',
            'Manga-Lens-Local/app/preferences.json',
            'Manga-Lens-Local/app/paired-clients.json',
            'Manga-Lens-Local/app/.RUNTIME/Logs/x.txt',
            'Manga-Lens-Local/app/x.GGUF',
        ]
        for member in refused:
            with self.subTest(member=member):
                with self.assertRaises((AssertionError, ValueError)) as ctx:
                    self.mod.check_member_policy([member])
                self.assertIn(member, str(ctx.exception))

    def test_accepts_allowed_members(self):
        allowed = [
            'Manga-Lens-Local/app/reader/service.py',
            'Manga-Lens-Local/runtimes/python/Lib/__pycache__/os.cpython-313.pyc',
        ]
        self.mod.check_member_policy(allowed)


class ExtensionFilesTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_complete_chromium_manifest_passes(self):
        manifest = {
            'manifest_version': 3,
            'name': 'Manga Lens',
            'version': '0.1.0',
            'background': {'service_worker': 'background.js'},
            'content_scripts': [
                {
                    'matches': ['<all_urls>'],
                    'js': ['content.js', 'helper.js'],
                    'css': ['styles.css'],
                }
            ],
            'action': {
                'default_popup': 'popup.html',
                'default_icon': {'16': 'icons/16.png', '48': 'icons/48.png'},
            },
            'options_ui': {'page': 'options.html'},
            'icons': {'128': 'icons/128.png'},
        }
        files = {
            'manifest.json',
            'background.js',
            'content.js',
            'helper.js',
            'styles.css',
            'popup.html',
            'icons/16.png',
            'icons/48.png',
            'options.html',
            'icons/128.png',
        }
        self.mod.check_extension_files(manifest, files, 'chromium')

    def test_complete_firefox_manifest_passes(self):
        manifest = {
            'manifest_version': 3,
            'name': 'Manga Lens',
            'version': '0.1.0',
            'background': {'scripts': ['bg-init.js', 'bg-main.js']},
            'content_scripts': [
                {
                    'matches': ['<all_urls>'],
                    'js': ['content.js'],
                    'css': ['content.css'],
                }
            ],
            'action': {
                'default_popup': 'popup.html',
                'default_icon': 'icons/default.png',
            },
            'options_page': 'options_legacy.html',
            'icons': {'48': 'icons/48.png', '128': 'icons/128.png'},
        }
        files = {
            'manifest.json',
            'bg-init.js',
            'bg-main.js',
            'content.js',
            'content.css',
            'popup.html',
            'icons/default.png',
            'options_legacy.html',
            'icons/48.png',
            'icons/128.png',
        }
        self.mod.check_extension_files(manifest, files, 'firefox')

    def test_missing_each_named_file_is_refused(self):
        manifest = {
            'manifest_version': 3,
            'background': {
                'service_worker': 'sw.js',
                'scripts': ['bg1.js', 'bg2.js'],
            },
            'content_scripts': [
                {'js': ['cs1.js'], 'css': ['cs1.css']},
                {'js': ['cs2.js'], 'css': ['cs2.css']},
            ],
            'action': {
                'default_popup': 'popup.html',
                'default_icon': {'32': 'icons/32.png'},
            },
            'options_ui': {'page': 'options_ui.html'},
            'options_page': 'options_page.html',
            'icons': {'16': 'icons/16.png', '48': 'icons/48.png'},
        }
        all_files = {
            'sw.js',
            'bg1.js',
            'bg2.js',
            'cs1.js',
            'cs1.css',
            'cs2.js',
            'cs2.css',
            'popup.html',
            'icons/32.png',
            'options_ui.html',
            'options_page.html',
            'icons/16.png',
            'icons/48.png',
        }
        for missing in sorted(all_files):
            with self.subTest(missing=missing):
                with self.assertRaises(ValueError) as ctx:
                    self.mod.check_extension_files(manifest, all_files - {missing}, 'chromium')
                self.assertIn(missing, str(ctx.exception))

    def test_default_icon_as_string_present_and_missing(self):
        manifest = {
            'manifest_version': 3,
            'action': {'default_icon': 'icons/action.png'},
        }
        self.mod.check_extension_files(manifest, {'icons/action.png'}, 'chromium')
        with self.assertRaises(ValueError) as ctx:
            self.mod.check_extension_files(manifest, set(), 'chromium')
        self.assertIn('icons/action.png', str(ctx.exception))


    def test_absent_keys_are_fine(self):
        self.mod.check_extension_files({}, set(), 'chromium')
        self.mod.check_extension_files(
            {
                'manifest_version': 3,
                'background': {},
                'action': {},
                'content_scripts': [{'matches': ['<all_urls>']}],
            },
            set(),
            'firefox',
        )


@unittest.skipUnless(shutil.which('node') is not None, 'node is not on PATH')
class MakeIconTests(unittest.TestCase):
    def _run_make_icon(self, target: Path, png_path: Path):
        return subprocess.run(
            ['node', 'scripts/make-icon.mjs', str(target), str(png_path)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_refuses_png_cut_short_after_ihdr_and_leaves_target_untouched(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            png_path = tmp_dir / 'truncated.png'
            png_path.write_bytes(build_ihdr_only_png(64, 64))

            new_target = tmp_dir / 'new.ico'
            res_new = self._run_make_icon(new_target, png_path)
            self.assertNotEqual(res_new.returncode, 0)
            self.assertFalse(new_target.exists())

            existing_target = tmp_dir / 'existing.ico'
            sentinel = b'existing-icon-bytes'
            existing_target.write_bytes(sentinel)
            res_existing = self._run_make_icon(existing_target, png_path)
            self.assertNotEqual(res_existing.returncode, 0)
            self.assertEqual(existing_target.read_bytes(), sentinel)

    def test_accepts_complete_valid_png_and_writes_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            png_path = tmp_dir / 'valid.png'
            png_path.write_bytes(build_valid_png(64, 64))

            target = tmp_dir / 'out.ico'
            res = self._run_make_icon(target, png_path)
            self.assertEqual(res.returncode, 0, msg=res.stderr)
            self.assertTrue(target.is_file())
            self.assertGreater(len(target.read_bytes()), 0)


class RestorationFilesTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_returns_sorted_restorer_and_source_paths_case_insensitively(self):
        shipped = {
            '.runtime/Restorer/big-lama.pt',
            '.runtime/restorer-source/big-lama.pt',
            '.runtime/restorer/lama.onnx',
            '.runtime/reader-venv/x',
        }
        self.assertEqual(
            self.mod.restoration_files(shipped),
            [
                '.runtime/Restorer/big-lama.pt',
                '.runtime/restorer-source/big-lama.pt',
                '.runtime/restorer/lama.onnx',
            ],
        )


class MachineFolderChecksTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_verify_release()

    def test_refuses_machine_folder_in_all_spellings_offsets_and_cases(self):
        """Machine folders followed by a separator fail regardless of encoding, offset, or case."""
        name = 'Manga-Lens-Local/app/reader/service.py'
        folders = [Path(r'C:\Users\Someone')]
        cases = [
            ('backslash', rb'path=C:\Users\Someone\app\file.py'),
            ('doubled_backslash', rb'{"path": "C:\\Users\\Someone\\app\\file.py"}'),
            ('forward_slash', rb'C:/Users/Someone/app/file.py'),
            ('mixed_case', rb'c:\users\SOMEONE\x'),
            ('utf16le_even', r'C:\Users\Someone\x'.encode('utf-16-le')),
            ('utf16le_odd', b'a' + r'c:\USERS\someone\x'.encode('utf-16-le')),
        ]
        for label, content in cases:
            with self.subTest(label=label):
                with self.assertRaises(ValueError) as ctx:
                    self.mod.check_machine_folders(name, content, folders)
                self.assertIn(name, str(ctx.exception))

    def test_allows_longer_prefix_drive_only_empty_folders_and_pinned_python(self):
        """Prefix-only names, drive-only roots, empty lists, and pinned Python runtime pass."""
        app_member = 'Manga-Lens-Local/app/reader/service.py'
        self.assertIsNone(self.mod.check_machine_folders(app_member, rb'C:\Users\Someoneelse\x', [r'C:\Users\Someone']))
        self.assertIsNone(self.mod.check_machine_folders(app_member, rb'C:\Windows\System32\x', ['C:\\']))
        self.assertIsNone(self.mod.check_machine_folders(app_member, rb'C:\Users\Someone\x', []))
        self.assertIsNone(
            self.mod.check_machine_folders(
                'Manga-Lens-Local/runtimes/python/Lib/site.py',
                rb'C:\Users\Someone\x',
                [r'C:\Users\Someone'],
            )
        )

    def test_machine_folders_reads_home_repo_and_non_empty_cargo_env(self):
        """machine_folders returns home, repo root, and non-empty CARGO_HOME/CARGO_TARGET_DIR."""
        fake_home = r'C:\Users\TestUser'
        cargo_home = r'C:\CargoHome'
        cargo_target = r'C:\CargoTarget'
        with mock.patch.dict(
            os.environ,
            {
                'USERPROFILE': fake_home,
                'HOME': fake_home,
                'CARGO_HOME': cargo_home,
                'CARGO_TARGET_DIR': cargo_target,
            },
            clear=False,
        ):
            with_cargo = self.mod.machine_folders()
        self.assertIsInstance(with_cargo, list)
        self.assertEqual(
            {Path(p) for p in with_cargo},
            {Path(fake_home), ROOT, Path(cargo_home), Path(cargo_target)},
        )

        env = os.environ.copy()
        env['USERPROFILE'] = fake_home
        env['HOME'] = fake_home
        env['CARGO_HOME'] = ''
        env.pop('CARGO_TARGET_DIR', None)
        with mock.patch.dict(os.environ, env, clear=True):
            without_cargo = self.mod.machine_folders()
        self.assertIsInstance(without_cargo, list)
        self.assertEqual({Path(p) for p in without_cargo}, {Path(fake_home), ROOT})


if __name__ == '__main__':
    unittest.main()
