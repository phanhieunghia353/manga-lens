"""Support archive/reference checks only; no AI or model downloads."""
import json,subprocess,sys,tempfile,unittest,zipfile
from pathlib import Path
ROOT=Path(__file__).resolve().parents[1]
class ExistingArchives(unittest.TestCase):
    def run_plan(self,base,name,data=b'fixture'):
        archives={}
        for kind,entry in [('llama',name),('ctd','source/LICENSE')]:
            archive=base/(kind+'.zip')
            with zipfile.ZipFile(archive,'w') as output:
                item=zipfile.ZipInfo('placeholder');item.filename=entry
                output.writestr(item,data)
            archives[kind]={'archive':str(archive),'target':str(base/kind)}
        request=base/'request.json';request.write_text(json.dumps(archives),encoding='utf-8')
        return subprocess.run([sys.executable,'-B',str(ROOT/'reader/extract_existing.py'),str(request)],capture_output=True)
    def test_support_extraction_and_existing_runtime_is_not_overwritten(self):
        with tempfile.TemporaryDirectory() as folder:
            base=Path(folder)
            self.assertEqual(self.run_plan(base,'llama-server.exe').returncode,0)
            self.assertEqual((base/'ctd/LICENSE').read_bytes(),b'fixture')
            (base/'llama/llama-server.exe').write_bytes(b'user changed runtime')
            self.assertNotEqual(self.run_plan(base,'llama-server.exe').returncode,0)
            self.assertEqual((base/'llama/llama-server.exe').read_bytes(),b'user changed runtime')
    def test_archive_path_escape_and_windows_drives_are_rejected(self):
        for name in ('../outside.txt','C:/outside.txt','folder\\outside.txt','/absolute.txt'):
            with self.subTest(name=name),tempfile.TemporaryDirectory() as folder:
                base=Path(folder);self.assertNotEqual(self.run_plan(base,name).returncode,0)
                self.assertFalse((base/'outside.txt').exists())
    def test_reference_path_reads_external_model_without_moving_it(self):
        sys.path.insert(0,str(ROOT/'reader'))
        import asset_paths
        previous=asset_paths.ROOT
        try:
            with tempfile.TemporaryDirectory() as folder:
                base=Path(folder);app=base/'app';(app/'.runtime').mkdir(parents=True);model=base/'external.pt';model.write_bytes(b'fixture')
                asset_paths.ROOT=app
                self.assertIsNone(asset_paths.references())
                (app/'.runtime/model-assets.json').write_text(json.dumps({'schemaVersion':1,'restorerPath':str(model)}),encoding='utf-8')
                self.assertEqual(asset_paths.restorer_path(),model);self.assertEqual(model.read_bytes(),b'fixture')
        finally:asset_paths.ROOT=previous

    def test_bootstrap_loads_library_paths_with_unicode_and_semicolons(self):
        with tempfile.TemporaryDirectory() as folder:
            base=Path(folder);library=base/'Thư viện; riêng';library.mkdir();(library/'portable_fixture_module.py').write_text('VALUE=42',encoding='utf-8')
            script=base/'entry.py';script.write_text('import portable_fixture_module as m,sys,json;print(json.dumps([m.VALUE,sys.argv[1]]))',encoding='utf-8')
            result=subprocess.run([sys.executable,'-B',str(ROOT/'reader/launch_local.py'),json.dumps([str(library)]),str(script),'đối số'],capture_output=True,text=True,encoding='utf-8',env={**__import__('os').environ,'PYTHONUTF8':'1'})
            self.assertEqual(result.returncode,0,result.stderr);self.assertEqual(json.loads(result.stdout),[42,'đối số'])
