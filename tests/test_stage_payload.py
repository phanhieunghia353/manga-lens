"""scripts/stage-payload.py: archives never write outside their folder."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path

spec = importlib.util.spec_from_file_location('stage_payload', Path(__file__).resolve().parents[1] / 'scripts' / 'stage-payload.py')
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)


class Unpack(unittest.TestCase):
    def archive(self, folder, names):
        path = Path(folder) / 'a.zip'
        with zipfile.ZipFile(path, 'w') as archive:
            for name in names:
                archive.writestr(name, b'x')
        return path

    def test_strips_the_top_folder_and_keeps_the_rest(self):
        with tempfile.TemporaryDirectory() as folder:
            archive = self.archive(folder, ['top/LICENSE', 'top/utils/a.py'])
            target = Path(folder) / 'vendor'
            stage.unpack(archive, target, 1)
            self.assertTrue((target / 'LICENSE').is_file())
            self.assertTrue((target / 'utils' / 'a.py').is_file())

    def test_entries_that_escape_are_refused_before_anything_is_written_outside(self):
        for bad in ['../evil.txt', 'top/../../evil.txt', '/abs.txt', 'C:/evil.txt', 'top\\..\\evil.txt']:
            with self.subTest(bad), tempfile.TemporaryDirectory() as folder:
                archive = self.archive(folder, [bad])
                with self.assertRaises(ValueError):
                    stage.unpack(archive, Path(folder) / 'vendor', 0)
                self.assertFalse((Path(folder) / 'evil.txt').exists())

    def test_an_existing_file_is_never_overwritten(self):
        with tempfile.TemporaryDirectory() as folder:
            archive = self.archive(folder, ['a.txt'])
            target = Path(folder) / 'out'
            target.mkdir()
            (target / 'a.txt').write_bytes(b'keep')
            with self.assertRaises(FileExistsError):
                stage.unpack(archive, target, 0)
            self.assertEqual((target / 'a.txt').read_bytes(), b'keep')


class Pins(unittest.TestCase):
    def wheel(self, folder, names):
        path = Path(folder) / 'x-2.whl'
        with zipfile.ZipFile(path, 'w') as archive:
            for name in names:
                archive.writestr(name, b'x')
        return {'name': 'x', 'package': 'X', 'version': '2', 'replaces': '1', 'file': 'x-2.whl', 'bytes': path.stat().st_size, 'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}

    def test_a_list_that_is_not_the_pinned_one_is_refused_before_anything_is_copied(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / 'source' / 'desktop').mkdir(parents=True)
            (root / 'source' / 'desktop' / 'background-payload.json').write_text('{"schemaVersion": 1, "files": []}', encoding='utf-8')
            (root / 'repo' / 'packaging').mkdir(parents=True)
            (root / 'repo' / 'packaging' / 'runtime-lock.json').write_text(json.dumps({'payload': {'manifestSha256': '0' * 64}, 'wheels': []}), encoding='utf-8')
            (root / 'app').mkdir()
            with self.assertRaisesRegex(ValueError, 'not the pinned one'):
                stage.stage_from_020(root / 'source', root / 'app', root / 'repo', root)
            self.assertEqual(list((root / 'app').iterdir()), [])

    def test_the_replaced_library_is_left_out_and_nothing_else(self):
        wheels = [{'name': 'pillow', 'package': 'PIL', 'replaces': '12.3.0'}]
        site = stage.SITE
        for path in ['PIL/Image.py', 'pil/_imaging.pyd', 'pillow-12.3.0.dist-info/RECORD']:
            self.assertTrue(stage.replaced(site + path, wheels), path)
        for path in ['PILX/a.py', 'pillow-13.0.0.dist-info/RECORD', 'torch/PIL/a.py', 'numpy/__init__.py']:
            self.assertFalse(stage.replaced(site + path, wheels), path)
        self.assertFalse(stage.replaced('.runtime/PIL/a.py', wheels))

    def test_a_wheel_installs_only_its_pinned_bytes_its_own_folders_and_over_nothing(self):
        good = ['X/__init__.py', 'x-2.dist-info/METADATA']
        with tempfile.TemporaryDirectory() as folder:
            wheel, target = self.wheel(folder, good), Path(folder) / 'site'
            target.mkdir()
            stage.install(wheel, Path(folder), target)
            self.assertTrue((target / 'X' / '__init__.py').is_file())
            with self.assertRaisesRegex(ValueError, 'still there'):
                stage.install(wheel, Path(folder), target)
        for names in [good + ['evil.pth'], good + ['X/../evil.py'], good + ['Y/a.py'], good + ['/X/a.py']]:
            with self.subTest(names[-1]), tempfile.TemporaryDirectory() as folder:
                wheel, target = self.wheel(folder, names), Path(folder) / 'site'
                target.mkdir()
                with self.assertRaises(ValueError):
                    stage.install(wheel, Path(folder), target)
                self.assertEqual(list(target.iterdir()), [])
        with tempfile.TemporaryDirectory() as folder:
            wheel, target = {**self.wheel(folder, good), 'sha256': '0' * 64}, Path(folder) / 'site'
            target.mkdir()
            with self.assertRaisesRegex(ValueError, 'changed'):
                stage.install(wheel, Path(folder), target)

    def test_the_repository_pins_match_each_other(self):
        root = Path(__file__).resolve().parents[1]
        lock = json.loads((root / 'packaging' / 'runtime-lock.json').read_text('utf-8'))
        requirements = (root / 'packaging' / 'requirements-windows.lock.txt').read_text('utf-8')
        probe = (root / 'reader' / 'check_dependencies.py').read_text('utf-8')
        for wheel in lock['wheels']:
            self.assertIn(f"{wheel['name']}=={wheel['version']}", requirements)
            self.assertNotIn(f"{wheel['name']}=={wheel['replaces']}", requirements)
            self.assertRegex(probe, rf"'{re.escape(wheel['name'])}':\s*'{re.escape(wheel['version'])}'")
            self.assertTrue(wheel['url'].startswith('https://files.pythonhosted.org/') and wheel['url'].endswith('/' + wheel['file']))


class BuiltPayload(unittest.TestCase):
    def _create_synthetic_env(
        self,
        root,
        *,
        extra_files=None,
        extra_entries=None,
        manifest_overrides=None,
        pin_manifest=True,
    ):
        repo = root / 'repo'
        built = root / 'built'
        app = root / 'app'
        app.mkdir()
        (repo / 'packaging').mkdir(parents=True)
        (repo / 'reader').mkdir(parents=True)

        req_bytes = b'pillow==12.3.0\n'
        (repo / 'packaging' / 'requirements-windows.lock.txt').write_bytes(req_bytes)
        (repo / 'reader' / 'check_dependencies.py').write_text(
            'import json\nprint(json.dumps({"compatible": True}))\n',
            encoding='utf-8',
        )

        runtime_files = {
            'ctd/comictextdetector.onnx': b'ctd-onnx',
            'ctd/source.zip': b'ctd-zip',
            'ctd/vendor/LICENSE': b'GPL-3.0',
            'restorer/lama.onnx': b'lama-onnx',
            'translator/LICENSE-llama.cpp': b'llama-license',
            'translator/llama/llama-server.exe': b'exe',
            'model-cache/models--org--model/snapshots/rev1/config.json': b'{"ocr": 1}',
            'ocr-models/m1/model.onnx': b'ocr-m1',
            'detector-models/d1/det.onnx': b'det-d1',
            'reader-venv/Lib/site-packages/torch/__init__.py': b'# torch',
            'reader-venv/Lib/site-packages/torch/lib/torch_cpu.dll': b'dll',
            'reader-venv/Lib/site-packages/manga_ocr/ocr.py': b'# ocr',
            'reader-venv/Lib/site-packages/transformers/__init__.py': b'# transformers',
            'reader-venv/Lib/site-packages/cv2/__init__.py': b'# cv2',
            'reader-venv/Lib/site-packages/onnxruntime/__init__.py': b'# ort',
        }
        if extra_files:
            runtime_files.update(extra_files)

        hashes = {}
        file_records = []
        for rel, content in runtime_files.items():
            target = built / '.runtime' / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(content)
            digest = hashlib.sha256(content).hexdigest()
            hashes[rel] = digest
            file_records.append({'path': '.runtime/' + rel, 'sha256': digest, 'bytes': len(content)})

        if extra_entries:
            file_records.extend(extra_entries)

        locks = {
            'ctd-lock.json': {
                'modelSha256': hashes['ctd/comictextdetector.onnx'],
                'sourceSha256': hashes['ctd/source.zip'],
            },
            'ocr-lock.json': {
                'repo': 'org/model',
                'revision': 'rev1',
                'files': [{
                    'name': 'config.json',
                    'sha256': hashes['model-cache/models--org--model/snapshots/rev1/config.json'],
                    'gitSha1': stage.git_blob_sha1(runtime_files['model-cache/models--org--model/snapshots/rev1/config.json']),
                }],
            },
            'restorer-lock.json': {'sha256': hashes['restorer/lama.onnx']},
            'translator-lock.json': {
                'runtime': {
                    'sha256': 'a' * 64,
                    'licenseSha256': hashes['translator/LICENSE-llama.cpp'],
                },
            },
            'ocr-catalog-lock.json': {'models': {'m1': {'files': {'model.onnx': {'sha256': hashes['ocr-models/m1/model.onnx']}}}}},
            'detector-catalog-lock.json': {'models': {'d1': {'files': {'det.onnx': {'sha256': hashes['detector-models/d1/det.onnx']}}}}},
        }
        for name, data in locks.items():
            (repo / 'reader' / name).write_text(json.dumps(data), encoding='utf-8')

        wheel_sha = 'b' * 64
        manifest = {
            'schemaVersion': 2,
            'source': '0.25.3 build payload',
            'components': list(stage.REQUIRED_COMPONENTS),
            'translationModelBundled': False,
            'requirementsSha256': hashlib.sha256(req_bytes).hexdigest(),
            'wheels': [{'name': 'pillow', 'version': '12.3.0', 'sha256': wheel_sha}],
            'files': file_records,
        }
        if manifest_overrides:
            manifest.update(manifest_overrides)

        manifest_bytes = json.dumps(manifest, indent=2).encode('utf-8')
        (built / 'payload.json').write_bytes(manifest_bytes)

        runtime_lock = {
            'payload': {
                'built': {
                    'version': '0.25.3',
                    'manifestSha256': hashlib.sha256(manifest_bytes).hexdigest() if pin_manifest else '0' * 64,
                }
            },
            'wheels': [{
                'name': 'pillow',
                'version': '12.3.0',
                'replaces': '12.2.0',
                'package': 'PIL',
                'file': 'pillow.whl',
                'bytes': 1,
                'sha256': wheel_sha,
                'url': 'https://example.invalid/pillow.whl',
            }],
        }
        (repo / 'packaging' / 'runtime-lock.json').write_text(json.dumps(runtime_lock), encoding='utf-8')
        return built, app, repo

    def test_valid_built_payload_stages_and_ignores_unlisted_files(self):
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(Path(folder))
            (built / '.runtime' / 'unlisted.txt').write_bytes(b'ignore-me')
            (built / 'extra.txt').write_bytes(b'ignore-me-too')
            with contextlib.redirect_stdout(io.StringIO()):
                stage.stage_from_built(built, app, repo)
            self.assertTrue((app / 'payload.json').is_file())
            self.assertFalse((app / '.runtime' / 'unlisted.txt').exists())
            self.assertFalse((app / 'extra.txt').exists())
            staged = json.loads((app / 'payload.json').read_text('utf-8'))
            self.assertNotIn('.runtime/unlisted.txt', {entry['path'] for entry in staged['files']})

    def test_manifest_sha256_mismatch_is_refused_before_anything_is_copied(self):
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(Path(folder), pin_manifest=False)
            with self.assertRaisesRegex(ValueError, 'SHA-256 does not match'):
                stage.stage_from_built(built, app, repo)
            self.assertEqual(list(app.iterdir()), [])

    def test_listed_file_with_modified_bytes_or_size_is_refused(self):
        for label, tampered in [('same_size_different_bytes', b'CTD-ONNX'), ('different_size', b'ctd-onnx-longer')]:
            with self.subTest(label), tempfile.TemporaryDirectory() as folder:
                built, app, repo = self._create_synthetic_env(Path(folder))
                (built / '.runtime' / 'ctd' / 'comictextdetector.onnx').write_bytes(tampered)
                with self.assertRaisesRegex(ValueError, 'changed or missing'):
                    stage.stage_from_built(built, app, repo)
                self.assertFalse((app / '.runtime' / 'ctd' / 'comictextdetector.onnx').exists())

    def test_unsafe_or_duplicate_listed_paths_are_refused(self):
        for bad in ['.runtime/../evil.txt', '.runtime/sub/../evil.txt', 'other/file.txt', 'payload.json', '.runtime_other/file.txt']:
            with self.subTest(bad), tempfile.TemporaryDirectory() as folder:
                built, app, repo = self._create_synthetic_env(
                    Path(folder),
                    extra_entries=[{'path': bad, 'bytes': 1, 'sha256': 'c' * 64}],
                )
                with self.assertRaisesRegex(ValueError, 'Unexpected payload entry'):
                    stage.stage_from_built(built, app, repo)
        for label, dup in [('exact', '.runtime/dup.txt'), ('case_folded', '.runtime/Dup.txt')]:
            with self.subTest(label), tempfile.TemporaryDirectory() as folder:
                digest = hashlib.sha256(b'x').hexdigest()
                built, app, repo = self._create_synthetic_env(
                    Path(folder),
                    extra_files={'dup.txt': b'x'},
                    extra_entries=[{'path': dup, 'bytes': 1, 'sha256': digest}],
                )
                with self.assertRaisesRegex(ValueError, 'Duplicate payload entry'):
                    stage.stage_from_built(built, app, repo)

    def test_mismatched_wheels_or_requirements_sha256_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                manifest_overrides={'requirementsSha256': 'f' * 64},
            )
            with self.assertRaisesRegex(ValueError, 'requirementsSha256 differs'):
                stage.stage_from_built(built, app, repo)
            self.assertEqual(list(app.iterdir()), [])

        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                manifest_overrides={'wheels': [{'name': 'pillow', 'version': '99.0.0', 'sha256': 'b' * 64}]},
            )
            with self.assertRaisesRegex(ValueError, 'wheels differ'):
                stage.stage_from_built(built, app, repo)
            self.assertEqual(list(app.iterdir()), [])

    def test_llama_vulkan_zip_in_built_payload_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                extra_files={'translator/llama-vulkan.zip': b'zipdata'},
            )
            with self.assertRaisesRegex(ValueError, r'llama-vulkan\.zip'):
                stage.stage_from_built(built, app, repo)

    def test_directory_junction_in_built_payload_is_refused(self):
        if os.name != 'nt':
            self.skipTest('Windows directory junction test')
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            built, app, repo = self._create_synthetic_env(root)
            ctd_dir = built / '.runtime' / 'ctd'
            real_ctd = root / 'ctd_real'
            shutil.move(str(ctd_dir), str(real_ctd))
            created = subprocess.run(
                ['cmd', '/C', 'mklink', '/J', str(ctd_dir), str(real_ctd)],
                capture_output=True,
                text=True,
            )
            if created.returncode != 0:
                self.skipTest(f'mklink /J failed: {created.stderr.strip()}')
            with self.assertRaisesRegex(ValueError, 'link directory'):
                stage.stage_from_built(built, app, repo)

    def test_pip_bin_launchers_are_left_out_and_other_files_stay(self):
        """Launchers under site-packages/bin/ never reach the staged app or payload.json."""
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                extra_files={
                    'reader-venv/Lib/site-packages/bin/hf.exe': b'launcher-exe',
                    'reader-venv/Lib/site-packages/bin/deep/x.txt': b'launcher-txt',
                },
            )
            source_manifest = json.loads((built / 'payload.json').read_text('utf-8'))
            with contextlib.redirect_stdout(io.StringIO()):
                stage.stage_from_built(built, app, repo)

            site = app / '.runtime' / 'reader-venv' / 'Lib' / 'site-packages'
            self.assertFalse((site / 'bin').exists())
            staged = json.loads((app / 'payload.json').read_text('utf-8'))
            staged_paths = {entry['path'] for entry in staged['files']}
            self.assertFalse(any(p.casefold().startswith((stage.SITE + 'bin/').casefold()) for p in staged_paths))

            expected_others = [
                entry['path'] for entry in source_manifest['files']
                if not entry['path'].casefold().startswith((stage.SITE + 'bin/').casefold())
            ]
            self.assertEqual(staged_paths, set(expected_others))
            for rel in expected_others:
                self.assertEqual((app / rel).read_bytes(), (built / rel).read_bytes(), rel)

    def test_similar_paths_outside_site_packages_bin_are_kept(self):
        """Files with similar names outside site-packages/bin/ still stage."""
        kept = {
            'reader-venv/Lib/site-packages/torch/bin/protoc.exe': b'protoc',
            'reader-venv/Lib/site-packages/binary/a.py': b'binary-a',
            'reader-venv/Lib/site-packages/bin.py': b'bin-mod',
        }
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(Path(folder), extra_files=kept)
            with contextlib.redirect_stdout(io.StringIO()):
                stage.stage_from_built(built, app, repo)

            staged_paths = {entry['path'] for entry in json.loads((app / 'payload.json').read_text('utf-8'))['files']}
            for rel, content in [*kept.items(), ('translator/llama/llama-server.exe', b'exe')]:
                full = '.runtime/' + rel
                self.assertIn(full, staged_paths)
                self.assertEqual((app / full).read_bytes(), content, full)

    def test_pip_bin_launchers_are_left_out_case_insensitively(self):
        """Windows path matching ignores case for site-packages/Bin/."""
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                extra_files={'reader-venv/Lib/site-packages/Bin/hf.exe': b'launcher'},
            )
            with contextlib.redirect_stdout(io.StringIO()):
                stage.stage_from_built(built, app, repo)

            site = app / '.runtime' / 'reader-venv' / 'Lib' / 'site-packages'
            self.assertFalse((site / 'Bin').exists())
            self.assertFalse((site / 'bin').exists())
            staged_paths = {entry['path'] for entry in json.loads((app / 'payload.json').read_text('utf-8'))['files']}
            self.assertNotIn('.runtime/reader-venv/Lib/site-packages/Bin/hf.exe', staged_paths)

    def test_left_out_bin_entries_still_enforce_duplicate_and_path_checks(self):
        """Left-out site-packages/bin/ entries are still checked for duplicates and unsafe paths."""
        digest = hashlib.sha256(b'x').hexdigest()
        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                extra_files={'reader-venv/Lib/site-packages/bin/hf.exe': b'x'},
                extra_entries=[{'path': '.runtime/reader-venv/Lib/site-packages/Bin/hf.exe', 'bytes': 1, 'sha256': digest}],
            )
            with self.assertRaises(ValueError):
                stage.stage_from_built(built, app, repo)

        with tempfile.TemporaryDirectory() as folder:
            built, app, repo = self._create_synthetic_env(
                Path(folder),
                extra_entries=[{'path': '.runtime/reader-venv/Lib/site-packages/bin/../evil.txt', 'bytes': 1, 'sha256': digest}],
            )
            with self.assertRaises(ValueError):
                stage.stage_from_built(built, app, repo)


if __name__ == '__main__':
    unittest.main()
