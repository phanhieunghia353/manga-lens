from collections import OrderedDict
import threading,unittest,sys
from pathlib import Path
from types import SimpleNamespace
import numpy as np
from PIL import Image
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
from ocr_backend import OnnxOCR
from ocr_runtime import CatalogOCR
from ocr_device_selection import BackendUnavailable,DeviceCandidate,DeviceEngine,DeviceState
from ocr_graph import CapacityExceeded

# Capacity fallback:
# a batch over the GPU limit is read again on a temporary CPU backend for that request only;
# the GPU backend stays the session's backend, and each batch reports the device that read it.

GPU_CANDIDATE=DeviceCandidate('directml',0,'intel','Intel GPU','dxgi:0')
CPU_CANDIDATE=DeviceCandidate('cpu',0,'cpu','CPU','cpu')

class CapacityTests(unittest.TestCase):
    def worker(self,mode='auto',fail=False,unavailable=False,cpu_succeeds_after=None):
        item=CatalogOCR.__new__(CatalogOCR);item.lock=threading.RLock();item.failure=None
        item.settings={'device':mode}
        item.assets=SimpleNamespace(model='charspot-small',source={'name':'CharSpot small','revision':'r1','license':'MIT'})
        events=[];batches=[];gpu_batches=[];cpu_attempts=[0]
        def gpu_read(images):
            gpu_batches.append(tuple(images))
            out=[]
            for image in images:
                if image=='long':raise CapacityExceeded('limit')
                if unavailable and image=='lost':raise BackendUnavailable('dml lost')
                out.append({'text':f'gpu:{image}'})
            events.append('gpu-read');return out
        def cpu_read(images):
            batches.append(tuple(images))
            return [{'text':f'cpu:{image}'} for image in images]
        gpu_backend=SimpleNamespace(candidate=GPU_CANDIDATE,fingerprint='gpu-fp',read_many=gpu_read,close=lambda:events.append('gpu-closed'))
        def opener(device):
            if device=='cpu':
                cpu_attempts[0]+=1
                if fail and (cpu_succeeds_after is None or cpu_attempts[0]<cpu_succeeds_after):
                    raise RuntimeError('fixture CPU failure')
                events.append('cpu-opened')
                backend=SimpleNamespace(candidate=CPU_CANDIDATE,fingerprint='cpu-fp',read_many=cpu_read,close=lambda:events.append('cpu-closed'))
                return backend,{'fallbacks':[],'fallbackReason':None}
            return gpu_backend,{'fallbacks':[],'fallbackReason':None}
        item.engine=DeviceEngine('OCR',mode,opener,cpu_backend='cpu')
        return item,events,batches,gpu_batches

    def test_catalog_ocr_holds_engine_and_drops_old_attributes(self):
        item,_,_,_=self.worker()
        for attr in ('settings','lock','failure','assets','engine'):
            self.assertTrue(hasattr(item,attr),attr)
        for old in ('backend','info','execution','_use','_open_cpu','open_ocr','fallback_reason'):
            self.assertFalse(hasattr(item,old),old)

    def test_auto_reads_the_whole_batch_again_on_a_temporary_cpu_backend(self):
        item,events,batches,gpu_batches=self.worker();images=['first','long','third']
        results=item.read_many(images)
        self.assertEqual(results,[{'text':'cpu:first'},{'text':'cpu:long'},{'text':'cpu:third'}])
        self.assertFalse(any(r['text'].startswith('gpu:') for r in results))
        self.assertEqual(gpu_batches,[('first','long','third')])
        self.assertEqual(batches,[('first','long','third')])
        self.assertEqual(events,['cpu-opened','cpu-closed'],'the CPU backend is closed after the batch; the GPU one is not')

    def test_the_gpu_backend_stays_for_the_next_request(self):
        item,events,_,_=self.worker()
        item.read_many(['long'])
        self.assertEqual(item.read_many(['short']),[{'text':'gpu:short'}])
        self.assertEqual(item.health()['execution']['device'],'gpu','the session device does not change')
        self.assertFalse(item.health()['execution']['gpuLost'])

    def test_each_batch_reports_the_device_that_read_it(self):
        item,_,_,_=self.worker()
        results,info=item.read_many_with_info(['long'])
        self.assertEqual(results,[{'text':'cpu:long'}])
        self.assertEqual(info['execution']['device'],'cpu')
        self.assertFalse(info['execution']['gpuLost'])
        self.assertTrue(info.get('fallbackReason'),'a reason comes with the CPU reading')
        self.assertEqual(set(info),{'ready','error','model','name','revision','pipelineFingerprint','requestedDevice','execution','fallbackReason','license'})
        results,info=item.read_many_with_info(['short'])
        self.assertEqual(results,[{'text':'gpu:short'}])
        self.assertEqual(info['execution']['device'],'gpu')
        self.assertFalse(info['execution']['gpuLost'])
        self.assertFalse(info.get('fallbackReason'))

    def test_the_reported_info_is_a_copy_of_that_batch(self):
        item,_,_,_=self.worker()
        _,first=item.read_many_with_info(['long'])
        item.read_many_with_info(['short'])
        self.assertEqual(first['execution']['device'],'cpu','a later batch does not change what an earlier one reported')

    def test_manual_gpu_never_silently_switches_to_cpu(self):
        item,events,batches,_=self.worker('gpu')
        with self.assertRaisesRegex(ValueError,'GPU'):item.read_many(['long'])
        self.assertEqual(events,[]);self.assertEqual(batches,[])

    def test_a_cpu_backend_that_cannot_open_fails_only_that_request(self):
        item,events,_,_=self.worker(fail=True)
        with self.assertRaises(BackendUnavailable):item.read_many(['long'])
        self.assertIsNone(item.failure,'the session is not broken')
        self.assertEqual(item.read_many(['short']),[{'text':'gpu:short'}])
        self.assertNotIn('gpu-closed',events)

    def test_auto_switches_to_cpu_permanently_when_gpu_is_unavailable(self):
        item,events,batches,gpu_batches=self.worker(unavailable=True);images=['first','lost','third']
        results,info=item.read_many_with_info(images)
        self.assertEqual(results,[{'text':'cpu:first'},{'text':'cpu:lost'},{'text':'cpu:third'}])
        self.assertFalse(any(r['text'].startswith('gpu:') for r in results))
        self.assertEqual(gpu_batches,[('first','lost','third')])
        self.assertEqual(batches,[('first','lost','third')])
        self.assertEqual(info['execution']['device'],'cpu')
        self.assertTrue(info['execution']['gpuLost'])
        self.assertTrue(info.get('fallbackReason'))
        self.assertEqual(events,['gpu-closed','cpu-opened'])
        results2,info2=item.read_many_with_info(['short'])
        self.assertEqual(results2,[{'text':'cpu:short'}])
        self.assertEqual(batches,[('first','lost','third'),('short',)])
        self.assertEqual(events,['gpu-closed','cpu-opened'])
        self.assertEqual(info2['execution']['device'],'cpu')
        self.assertTrue(info2['execution']['gpuLost'])
        self.assertEqual(item.health()['execution']['device'],'cpu')
        self.assertTrue(item.health()['execution']['gpuLost'])
        self.assertTrue(item.health().get('fallbackReason'))

    def test_manual_gpu_propagates_backend_unavailable_without_opening_cpu(self):
        item,events,batches,_=self.worker('gpu',unavailable=True)
        with self.assertRaises(BackendUnavailable):item.read_many(['lost'])
        self.assertEqual(events,[]);self.assertEqual(batches,[])

    def test_auto_closes_gpu_and_reports_unready_when_cpu_fallback_cannot_open(self):
        item,events,_,_=self.worker('auto',fail=True,unavailable=True,cpu_succeeds_after=2)
        with self.assertRaises(BackendUnavailable):item.read_many(['lost'])
        self.assertIn('gpu-closed',events)
        self.assertEqual(item.engine.state,DeviceState(None,None,True))
        health=item.health()
        self.assertFalse(health['ready'])
        self.assertIsNone(health['pipelineFingerprint'])
        self.assertEqual(health['execution'],{'backend':None,'device':'cpu','adapter':None,'precision':'float32','gpuLost':True})
        self.assertTrue(health['fallbackReason'])
        self.assertEqual(item.read_many(['short']),[{'text':'cpu:short'}])
        self.assertTrue(item.health()['ready'])

    def test_capacity_exceeded_on_test_picture_keeps_gpu_under_auto_and_errors_under_manual_gpu(self):
        vocab=['王','あ']
        def reply(text='',overflow=False):
            if overflow:
                return (np.zeros((4,),np.int64),np.zeros((4,),np.int64),np.zeros((4,4),np.float32),np.zeros((4,),np.float32),np.array(0,np.int64),np.array(True),np.array(0,np.int64))
            if not text:
                return (np.zeros((4,),np.int64),np.zeros((4,),np.int64),np.zeros((4,4),np.float32),np.zeros((4,),np.float32),np.array(0,np.int64),np.array(False),np.array(0,np.int64))
            return (np.array([vocab.index(text),0,0,0],np.int64),np.array([0,0,0,0],np.int64),np.zeros((4,4),np.float32),np.ones((4,),np.float32),np.array(1,np.int64),np.array(False),np.array(1,np.int64))

        def make_gpu(replies):
            q=list(replies)
            gpu=OnnxOCR.__new__(OnnxOCR)
            gpu.candidate=GPU_CANDIDATE
            gpu.lock=threading.RLock()
            gpu.closed=False
            gpu.profiling=False
            gpu.cache_size=4
            gpu.fingerprint='gpu-fp'
            gpu.sessions=OrderedDict({(256,512):SimpleNamespace(run=lambda _n,_i:q.pop(0))})
            gpu.builds=[];gpu.profiles=[];gpu.runtime_errors=()
            gpu.assets=SimpleNamespace(
                model='charspot-small',vocab=vocab,
                manifest={'candidateCapacity':4,'characterCapacity':4},
                core=SimpleNamespace(
                    preprocess=lambda img:(np.zeros((3,img.height,img.width),np.float32),(1.0,1.0)),
                    result=lambda sel,ids,*_a:{'text':''.join(vocab[int(ids[i])] for i in sel),'chars':[]},
                ),
            )
            return gpu

        crop=Image.new('RGB',(64,64),'white')
        events=[]
        gpu_auto=make_gpu([reply(''),reply(overflow=True),reply('あ')])
        def opener_auto(device):
            if device=='cpu':
                events.append('cpu-opened')
                cpu=SimpleNamespace(candidate=CPU_CANDIDATE,fingerprint='cpu-fp',read_many=lambda imgs:[{'text':'cpu'} for _ in imgs],close=lambda:events.append('cpu-closed'))
                return cpu,{'fallbacks':[],'fallbackReason':None}
            return gpu_auto,{'fallbacks':[],'fallbackReason':None}

        item=CatalogOCR.__new__(CatalogOCR)
        item.lock=threading.RLock();item.failure=None;item.settings={'device':'auto'}
        item.assets=SimpleNamespace(model='charspot-small',source={'name':'CharSpot small','revision':'r1','license':'MIT'})
        item.engine=DeviceEngine('OCR','auto',opener_auto,cpu_backend='cpu')

        results,info=item.read_many_with_info([crop])
        self.assertEqual(results,[{'text':'cpu'}])
        self.assertEqual(info['execution']['device'],'cpu')
        self.assertFalse(info['execution']['gpuLost'])
        self.assertFalse(gpu_auto.closed)
        self.assertEqual(events,['cpu-opened','cpu-closed'])
        self.assertEqual(item.health()['execution']['device'],'gpu')
        self.assertFalse(item.health()['execution']['gpuLost'])

        next_results,next_info=item.read_many_with_info([crop])
        self.assertEqual(next_results,[{'text':'あ','chars':[]}])
        self.assertEqual(next_info['execution']['device'],'gpu')

        gpu_manual=make_gpu([reply(''),reply(overflow=True)])
        manual_events=[]
        def opener_manual(device):
            if device=='cpu':
                manual_events.append('cpu-opened')
            return gpu_manual,{'fallbacks':[],'fallbackReason':None}
        manual=CatalogOCR.__new__(CatalogOCR)
        manual.lock=threading.RLock();manual.failure=None;manual.settings={'device':'gpu'}
        manual.assets=item.assets
        manual.engine=DeviceEngine('OCR','gpu',opener_manual,cpu_backend='cpu')
        with self.assertRaisesRegex(ValueError,'GPU') as ctx:
            manual.read_many_with_info([crop])
        self.assertNotIsInstance(ctx.exception,BackendUnavailable)
        self.assertEqual(manual_events,[])


class ReaderTests(unittest.TestCase):
    """/recognize carries the device of its own request, taken inside the reader's lock."""
    def test_recognize_returns_the_device_of_its_own_batch(self):
        import importlib.util
        if not importlib.util.find_spec('cv2'):self.skipTest('needs the line-crop dependencies')
        import numpy as np
        from PIL import Image
        from service import Reader
        y,x=np.indices((100,200));image=Image.fromarray(np.stack([x,y,x*0],axis=-1).astype('uint8'))
        region={'id':'g1','box':[0,0,1000,1000],'textLines':[{'id':'l1','polygon':[[50,100],[150,100],[150,900],[50,900]]}]}
        class FakeOcr:
            def read_many_with_info(self,images):
                return [{'text':'検証'} for _ in images],{'execution':{'backend':'cpu','device':'cpu'},'fallbackReason':'limit'}
            def read_many(self,images):return self.read_many_with_info(images)[0]
            def health(self):return {'execution':{'backend':'directml','device':'dml'},'fallbackReason':None}
        reader=Reader.__new__(Reader);reader.lock=threading.Lock();reader.ocr=FakeOcr();reader.component='ocr'
        result=reader.recognize(image,[region])
        self.assertEqual(result['regions'][0]['original'],'検証')
        self.assertEqual(result['execution']['device'],'cpu')
        self.assertEqual(result['ocr']['fallbackReason'],'limit')

if __name__=='__main__':unittest.main()
