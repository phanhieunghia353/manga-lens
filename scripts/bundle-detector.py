"""Copy only pinned detector catalog assets into a fresh portable stage. Build-time cache, never user config."""
import argparse,hashlib,json,shutil
from pathlib import Path

# Local staging cache for pinned files; the catalog lock is the only authority on content.
SOURCES={'ppocrv6-small':'.runtime/benchmarks/models/ppocrv6-small'}
GRAPHS={'ppocrv6-small':'.runtime/benchmarks/20261102-gpu-models-final/ppocrv6-small.onnx'}


def bundle(root,app):
    lock=json.loads((root/'reader/detector-catalog-lock.json').read_text(encoding='utf-8'))
    target=app/'.runtime/detector-models'
    if target.exists():raise ValueError('Detector payload must start in a fresh stage')
    count=0
    for model,entry in lock['models'].items():
        if 'files' not in entry:continue  # CTD assets are bundled by bundle-background.py from ctd-lock.json.
        for name,record in entry['files'].items():
            if Path(name).is_absolute() or '..' in Path(name).parts:raise ValueError('Unsafe catalog file')
            source=root/GRAPHS[model] if name==entry['gpuGraph'] else root/SOURCES[model]/name
            with source.open('rb') as stream:sha=hashlib.file_digest(stream,'sha256').hexdigest()
            if source.stat().st_size!=record['bytes'] or sha!=record['sha256']:raise ValueError('Unpinned detector asset: '+name)
            dest=target/model/name;dest.parent.mkdir(parents=True,exist_ok=True);shutil.copyfile(source,dest);count+=1
    print(json.dumps({'detectorCatalogBundled':True,'models':[m for m,e in lock['models'].items() if 'files' in e],'files':count}),flush=True)


if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('--app',required=True,type=Path);a=p.parse_args()
    bundle(Path(__file__).resolve().parents[1],a.app.resolve())
