"""Build a clean, pinned background payload from scratch (when the libraries or locks change). scripts/stage-payload.py then copies it into a release. Never copy a user's runtime wholesale."""
import argparse,hashlib,json,shutil,subprocess,sys
from pathlib import Path

def digest(file):
    with file.open('rb') as stream:return hashlib.file_digest(stream,'sha256').hexdigest()

def bundle(root,app,libraries,python):
    app=app.resolve();data=app/'.runtime'
    if data.exists():raise ValueError('Background payload must start in an empty build stage.')
    reader=root/'reader'
    load=lambda name:json.loads((reader/name).read_text('utf-8'))
    ctd,ocr,lama,llm=(load(name+'-lock.json') for name in ['ctd','ocr','restorer','translator'])
    source=root/'.runtime';ocr_folder='model-cache/models--'+ocr['repo'].replace('/','--')+'/snapshots/'+ocr['revision']
    assets=[('ctd/comictextdetector.onnx',ctd['modelSha256'],None),('ctd/source.zip',ctd['sourceSha256'],None),('restorer/big-lama.pt',lama['sha256'],None),('translator/llama-vulkan.zip',llm['runtime']['sha256'],None),('translator/LICENSE-llama.cpp',llm['runtime']['licenseSha256'],None)]
    assets += [(ocr_folder+'/'+f['name'],f.get('sha256'),f.get('gitSha1')) for f in ocr['files']]
    for relative,sha,git_sha in assets:
        file=source/relative
        if sha:
            if digest(file)!=sha:raise ValueError('Unpinned background asset: '+relative)
        else:
            content=file.read_bytes()
            if hashlib.sha1(b'blob '+str(len(content)).encode()+b'\0'+content).hexdigest()!=git_sha:raise ValueError('Unpinned OCR metadata: '+relative)
        target=data/relative;target.parent.mkdir(parents=True,exist_ok=True);shutil.copyfile(file,target)
    import importlib.util
    for name,script in [('bundle_catalog_ocr','bundle-ocr.py'),('bundle_catalog_detector','bundle-detector.py')]:
        spec=importlib.util.spec_from_file_location(name,root/'scripts'/script)
        catalog=importlib.util.module_from_spec(spec);spec.loader.exec_module(catalog);catalog.bundle(root,app)
    target=data/'reader-venv/Lib/site-packages'
    if not libraries.is_dir():raise ValueError('Prepare the pinned background library cache before building.')
    if any(p.is_symlink() for p in libraries.rglob('*')):raise ValueError('Library build cache must contain regular files, not links.')
    shutil.copytree(libraries,target,ignore=shutil.ignore_patterns('__pycache__','*.pyc','*.pyo'))
    probe=data/'build-probe.json';probe.write_text(json.dumps([str(target)]),encoding='utf-8')
    try:
        checked=subprocess.run([str(python),'-B',str(reader/'check_dependencies.py'),str(probe)],capture_output=True,text=True,encoding='utf-8',check=True)
        result=json.loads(checked.stdout.strip().splitlines()[-1])
        if not result['compatible']:raise ValueError('Bundled library import probe failed: '+str(result['issues']))
        # Verify every pinned dependency, including transitive packages, in the copied payload.
        verify="import importlib.metadata as m,sys;from pathlib import Path;sys.path.insert(0,sys.argv[1]);base=Path(sys.argv[1]).resolve();lines=Path(sys.argv[2]).read_text().splitlines();[(None if m.version(n)==v and Path(m.distribution(n).locate_file('')).resolve()==base else (_ for _ in ()).throw(ValueError('Library pin/path mismatch: '+n))) for n,v in (l.split('==') for l in lines if l.strip())];print('All library pins and owned paths verified.')"
        subprocess.run([str(python),'-B','-c',verify,str(target),str(root/'packaging/requirements-windows.lock.txt')],check=True)
    finally:probe.unlink(missing_ok=True)
    # Build probes must not leave import caches in the immutable release payload.
    files=[]
    for file in sorted(data.rglob('*')):
        if not file.is_file():continue
        if '__pycache__' in file.parts or file.suffix in ['.pyc','.pyo']:
            file.unlink();continue
        files.append({'path':file.relative_to(app).as_posix(),'sha256':digest(file),'bytes':file.stat().st_size})
    manifest={'schemaVersion':1,'components':['detector','ocr','restorer'],'translationModelBundled':False,'requirementsSha256':digest(root/'packaging/requirements-windows.lock.txt'),'files':files}
    (app/'desktop/background-payload.json').write_text(json.dumps(manifest,indent=2),encoding='utf-8')
    print(json.dumps({'backgroundBundled':True,'files':len(files),'bytes':sum(f['bytes'] for f in files),'libraryProbe':True}),flush=True)

if __name__=='__main__':
    parser=argparse.ArgumentParser();parser.add_argument('--app',type=Path,required=True);parser.add_argument('--libraries',type=Path,required=True);parser.add_argument('--python',type=Path,required=True);args=parser.parse_args()
    bundle(Path(__file__).resolve().parents[1],args.app,args.libraries,args.python)
