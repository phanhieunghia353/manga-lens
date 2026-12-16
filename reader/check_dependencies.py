"""Probe user-selected existing Manga Lens libraries using the bundled Python."""
import importlib, importlib.metadata as metadata, json, sys
from pathlib import Path

paths = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8-sig'))
allowed = [Path(p).resolve() for p in paths] + [Path(sys.base_prefix).resolve()]


def owned(file):
    value = Path(file).resolve()
    return any(value == base or base in value.parents for base in allowed)


sys.path[1:1] = paths
required = {
    'torch': '2.14.0', 'torchvision': '0.29.0', 'transformers': '5.17.0',
    'manga-ocr': '0.1.16', 'numpy': '2.5.3', 'opencv-python': '5.0.0.93',
    'pillow': '13.0.0', 'shapely': '2.1.2', 'pyclipper': '1.4.0',
}
versions = {}
issues = []
markers = []
for name, expected in required.items():
    try:
        distribution = metadata.distribution(name)
        version = distribution.version
        versions[name] = version
        marker = next(
            (
                file
                for file in distribution.files or []
                if file.name == 'METADATA' and file.parent.name.endswith('.dist-info')
            ),
            None,
        )
        if marker:
            resolved = Path(distribution.locate_file(marker)).resolve()
            markers.append(str(resolved))
            if not owned(resolved):
                issues.append(f'{name}: thư viện phải nằm trong portable')
        if version.split('+')[0] != expected:
            issues.append(f'{name}: cần {expected}, đang có {version}')
    except metadata.PackageNotFoundError:
        issues.append(f'Thiếu thư viện {name}')
if not issues:
    for name in (
        'torch', 'torchvision', 'transformers', 'manga_ocr',
        'numpy', 'cv2', 'PIL', 'shapely', 'pyclipper', 'fugashi',
    ):
        try:
            module = importlib.import_module(name)
            if getattr(module, '__file__', None) and not owned(module.__file__):
                issues.append(f'{name}: module nằm ngoài portable')
        except Exception as error:
            issues.append(f'{name}: {type(error).__name__}')
print(
    json.dumps(
        {'compatible': not issues, 'versions': versions, 'issues': issues, 'markers': markers},
        ensure_ascii=False,
    )
)
