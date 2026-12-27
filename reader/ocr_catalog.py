"""Pinned app-owned OCR assets. Loads only local pinned files, with no network access or arbitrary checkpoints."""
import hashlib
import importlib
import json
from pathlib import Path
import sys

from ocr_device_selection import BackendUnavailable
import pinned

ROOT = Path(__file__).resolve().parents[1]


def digest(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def selection(root=None):
    base = ROOT if root is None else Path(root)
    file = base / '.runtime/ocr/selection.json'
    if not file.exists():
        return {'schemaVersion': 1, 'model': 'nar-r16', 'device': 'auto'}
    if file.stat().st_size > 4096:
        raise ValueError('Cấu hình OCR quá lớn.')
    value = json.loads(file.read_text(encoding='utf-8-sig'))
    if (
        not isinstance(value, dict)
        or set(value) != {'schemaVersion', 'model', 'device'}
        or value['schemaVersion'] != 1
        or value['model'] not in ('manga-ocr', 'charspot-small', 'nar-r16')
        or value['device'] not in ('auto', 'cpu', 'gpu')
    ):
        raise ValueError('Cấu hình OCR không hợp lệ. Chọn lại model trong app.')
    return value


class OcrAssets:
    def __init__(self, model, root=None):
        raw_root = ROOT if root is None else Path(root)
        self.model = model
        lockfile = raw_root / 'reader/ocr-catalog-lock.json'
        catalog = json.loads(lockfile.read_text(encoding='utf-8'))
        if model not in ('charspot-small', 'nar-r16') or model not in catalog['models']:
            raise ValueError('Model không nằm trong danh mục OCR.')
        entry = catalog['models'][model]
        raw_folder = raw_root / '.runtime/ocr-models' / model
        pinned.verify_tree(raw_root, raw_folder, entry['files'])
        if entry['graph'] not in entry['files']:
            raise ValueError('Graph OCR không nằm trong danh sách ghim.')
        self.root = raw_root.resolve()
        self.folder = raw_folder.resolve()
        self.source = {k: entry[k] for k in ('name', 'revision', 'repository', 'license')}
        self.graph = self.folder / entry['graph']
        self.runtime_lock_sha = digest(lockfile)
        self.manifest = {
            'candidateCapacity': entry['gpuCapacity'].get('candidates'),
            'characterCapacity': entry['gpuCapacity']['characters'],
        }
        self.package = 'manga_ocr_charspot_small' if model == 'charspot-small' else 'manga_ocr_nar_small'
        pinned.check_imports(self.folder, [self.package])
        sys.dont_write_bytecode = True
        folder_str = str(self.folder)
        if sys.path[:1] != [folder_str]:
            sys.path.insert(0, folder_str)
        if model == 'charspot-small':
            self.core = importlib.import_module(self.package + '.core')
            pinned.check_imports(self.folder, [self.package])
            if (
                not getattr(self.core, '__file__', None)
                or not Path(self.core.__file__).resolve().is_relative_to(self.folder)
            ):
                raise ValueError('Sai nguồn mã model OCR.')
            config = json.loads((self.folder / 'config.json').read_text(encoding='utf-8'))
            vocab_path = (self.folder / config['vocab']).resolve()
            if not vocab_path.is_relative_to(self.folder):
                raise ValueError('Sai nguồn từ vựng OCR.')
            self.vocab = self.core.load_vocab(vocab_path, config['n_cls'])
        else:
            self.preprocess = importlib.import_module(self.package + '.preprocess')
            vocab_mod = importlib.import_module(self.package + '.vocab')
            pinned.check_imports(self.folder, [self.package])
            for origin in (self.preprocess, vocab_mod):
                if (
                    not getattr(origin, '__file__', None)
                    or not Path(origin.__file__).resolve().is_relative_to(self.folder)
                ):
                    raise ValueError('Sai nguồn mã model OCR.')
            self.vocab = vocab_mod.Vocab(self.folder / 'nar_vocabulary_6817.json')


def native_backend(assets, index):
    import torch
    if not torch.version.cuda or torch.version.hip or not torch.cuda.is_available():
        raise RuntimeError('PyTorch CUDA không khả dụng.')
    device = 'cuda:' + str(index)
    pinned.check_imports(assets.folder, [assets.package])
    module = importlib.import_module(assets.package + '.backends.cuda')
    pinned.check_imports(assets.folder, [assets.package])
    if (
        not getattr(module, '__file__', None)
        or not Path(module.__file__).resolve().is_relative_to(assets.folder)
    ):
        raise ValueError('Sai nguồn backend CUDA.')
    metadata = {
        'runtime': 'cuda',
        'device': device,
        'torchVersion': torch.__version__,
        'precision': 'float32',
        'sourceRevision': assets.source['revision'],
        'authorBackendSha256': digest(Path(module.__file__)),
    }
    try:
        metadata['name'] = torch.cuda.get_device_name(index)
        obj = (
            module.CudaBackend(assets.folder, precision='fp32', device=device)
            if assets.model == 'charspot-small'
            else module.CudaBackend(assets.folder, device=device, fp16=False, threads=1, compile=False)
        )
    except Exception as error:  # Whatever the library raises: our own files were checked above.
        raise BackendUnavailable(f'cuda-native: {type(error).__name__}: {error}') from error

    class Device:
        def __init__(self):
            self.device = device

        def synchronize(self, *_):
            torch.cuda.synchronize(device)

    return obj, Device(), metadata
