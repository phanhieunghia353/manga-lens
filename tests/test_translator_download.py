"""Byte-range response contracts verify resume/assembly/checksum behavior."""
import hashlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('prepare_translator', Path(__file__).resolve().parents[1] / 'reader/prepare_translator.py')
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class Response(io.BytesIO):
    def __init__(self, data, status, headers):
        super().__init__(data)
        self.status, self.headers = status, headers


class DownloadTests(unittest.TestCase):
    def setUp(self):
        self.base = Path(__file__).resolve().parents[1] / '.runtime/download-tests'
        self.base.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=self.base)
        def cleanup():
            if not Path(self.temp.name).resolve().is_relative_to(self.base.resolve()):
                raise ValueError('Test cleanup target escaped its workspace.')
            self.temp.cleanup()
        self.addCleanup(cleanup)
        self.path = Path(self.temp.name) / 'model.gguf'
        self.data = bytes(range(256)) * 4
        self.digest = hashlib.sha256(self.data).hexdigest()

    def response(self, request, **_):
        byte_range = request.headers.get('Range')
        if not byte_range:
            return Response(self.data, 200, {})
        first, _, last = byte_range.removeprefix('bytes=').partition('-')
        first, last = int(first), int(last) if last else len(self.data) - 1
        return Response(self.data[first:last+1], 206, {'Content-Range': f'bytes {first}-{last}/{len(self.data)}'})

    def test_parallel_resume_keeps_prefix_and_combines_exact_bytes(self):
        self.path.with_suffix('.gguf.partial').write_bytes(self.data[:91])
        with patch.object(MODULE, 'PARALLEL_THRESHOLD', 1), patch.object(MODULE.urllib.request, 'urlopen', self.response), patch.object(MODULE.time, 'sleep'):
            MODULE.download('https://example.invalid/model', self.path, self.digest, len(self.data))
        self.assertEqual(self.path.read_bytes(), self.data)
        self.assertFalse(self.path.with_suffix('.gguf.partial').exists())
        self.assertFalse(list(self.path.parent.glob('*.part-*')))

    def test_server_ignoring_range_never_activates_model(self):
        with patch.object(MODULE, 'PARALLEL_THRESHOLD', 1), patch.object(MODULE.urllib.request, 'urlopen', lambda *_args, **_kw: Response(self.data, 200, {})), patch.object(MODULE.time, 'sleep'):
            with self.assertRaisesRegex(ValueError, 'byte range'):
                MODULE.download('https://example.invalid/model', self.path, self.digest, len(self.data))
        self.assertFalse(self.path.exists())

    def test_wrong_checksum_never_activates_model(self):
        with patch.object(MODULE.urllib.request, 'urlopen', self.response):
            with self.assertRaisesRegex(ValueError, 'checksum'):
                MODULE.download('https://example.invalid/model', self.path, '0' * 64, len(self.data))
        self.assertFalse(self.path.exists())

    def test_verified_cache_never_needs_network(self):
        self.path.write_bytes(self.data)
        with patch.object(MODULE.urllib.request, 'urlopen', side_effect=AssertionError('network used')):
            MODULE.download('https://example.invalid/model', self.path, self.digest, len(self.data))


if __name__ == '__main__':
    unittest.main()
