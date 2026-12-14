"""Copy only pinned OCR catalog assets into a fresh portable stage. Build-time cache, never user config."""
import argparse,hashlib,json,shutil
from pathlib import Path


def bundle(root,app):
    lock=json.loads((root/'reader/ocr-catalog-lock.json').read_text(encoding='utf-8'))
    target=app/'.runtime/ocr-models'
    if target.exists():raise ValueError('OCR payload must start in a fresh stage')
    graphs={'charspot-small':'20261102-gpu-charspot-buckets-final/export','nar-r16':'20261102-gpu-tensor-final/export-nar-r16'}
    count=0
    for model,entry in lock['models'].items():
        for name,record in entry['files'].items():
            if Path(name).is_absolute() or '..' in Path(name).parts:raise ValueError('Unsafe catalog file')
            source=root/'.runtime/benchmarks/models'/('ocr-'+model)/name
            if name=='model-gpu.onnx':source=root/'.runtime/benchmarks'/graphs[model]/'model.onnx'
            elif model=='charspot-small' and name=='model.safetensors':source=root/'.runtime/benchmarks/gpu-models/charspot-small-native'/name
            with source.open('rb') as stream:sha=hashlib.file_digest(stream,'sha256').hexdigest()
            if source.stat().st_size!=record['bytes'] or sha!=record['sha256']:raise ValueError('Unpinned OCR asset: '+name)
            dest=target/model/name;dest.parent.mkdir(parents=True,exist_ok=True);shutil.copyfile(source,dest);count+=1
    print(json.dumps({'ocrCatalogBundled':True,'models':list(lock['models']),'files':count}),flush=True)


if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('--app',required=True,type=Path);a=p.parse_args()
    bundle(Path(__file__).resolve().parents[1],a.app.resolve())
