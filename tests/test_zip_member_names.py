"""Tests for Windows-safe ZIP member name checks in verify-release.py."""
import unittest

from test_release_safety import load_script


class ZipMemberNamesTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_script('verify-release.py')

    def test_refuses_windows_device_names(self):
        device_names = [
            'NUL',
            'nul.txt',
            'NUL .txt',
            'COM1.log',
            'LPT3',
            'COM\u00b9.txt',
            'LPT\u00b3',
            'CONIN$',
            'conout$.log',
            'aux.tar.gz',
            'PRN',
            'CON',
        ]
        for name in device_names:
            with self.subTest(name=name):
                with self.assertRaises(ValueError, msg=f'{name!r} must be refused'):
                    self.mod.check_member_names([f'Manga-Lens-Local/{name}'], 'test')

    def test_refuses_trailing_dot_or_space(self):
        for name in [
            'Manga-Lens-Local/app/popup.js.',
            'Manga-Lens-Local/a /b.txt',
        ]:
            with self.subTest(name=name):
                with self.assertRaises(ValueError, msg=f'{name!r} must be refused'):
                    self.mod.check_member_names([name], 'test')

    def test_refuses_forbidden_characters_and_control_chars(self):
        forbidden = list('<>:"|?*') + [chr(code) for code in range(0x20)]
        for ch in forbidden:
            name = f'Manga-Lens-Local/file{ch}name.txt'
            with self.subTest(char=repr(ch)):
                with self.assertRaises(ValueError, msg=f'{name!r} must be refused'):
                    self.mod.check_member_names([name], 'test')

    def test_refuses_file_and_folder_prefix_conflict(self):
        cases = [
            ['Manga-Lens-Local/a/b', 'Manga-Lens-Local/a/b/c.txt'],
            ['Manga-Lens-Local/A/B', 'Manga-Lens-Local/a/b/c.txt'],
        ]
        for names in cases:
            with self.subTest(names=names):
                with self.assertRaises(ValueError, msg=f'{names!r} must be refused'):
                    self.mod.check_member_names(names, 'test')

    def test_accepts_safe_names_together(self):
        safe_names = [
            'Manga-Lens-Local/app/dist/chromium/popup.js',
            'Manga-Lens-Local/a.b.c/x.y.z',
            'Manga-Lens-Local/CONSOLE.txt',
            'Manga-Lens-Local/COM10.txt',
            'Manga-Lens-Local/nulled.txt',
            'Manga-Lens-Local/app/README.vi.md',
        ]
        self.mod.check_member_names(safe_names, 'test')


if __name__ == '__main__':
    unittest.main()
