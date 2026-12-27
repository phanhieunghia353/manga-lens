import threading,unittest,sys
from pathlib import Path
from types import SimpleNamespace
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'reader'))
from ocr_runtime import CatalogOCR
from ocr_device_selection import BackendUnavailable
from ocr_graph import CapacityExceeded

# Capacity fallback:
# a batch over the GPU limit is read again on a temporary CPU backend for that request only;
# the GPU backend stays the session's backend, and each batch reports the device that read it.

GPU_INFO={'execution':{'backend':'directml','device':'dml'},'fallbackReason':None}

class CapacityTests(unittest.TestCase):
    def worker(self,mode='auto',fail=False,unavailable=False):
        item=CatalogOCR.__new__(CatalogOCR);item.lock=threading.RLock();item.failure=None
        item.settings={'device':mode};item.ort=None;item.output=Path('.')
        item.assets=SimpleNamespace(model='charspot-small',source={'name':'CharSpot small','revision':'r1','license':'MIT'})
        item.info=dict(GPU_INFO)
        events=[];batches=[]
        def gpu_read(images):
            if any(image=='long' for image in images):raise CapacityExceeded('limit')
            if unavailable and any(image=='lost' for image in images):raise BackendUnavailable('dml lost')
            events.append('gpu-read');return ['gpu']*len(images)
        item.backend=SimpleNamespace(candidate=SimpleNamespace(backend='directml'),fingerprint='gpu-fp',read_many=gpu_read,close=lambda:events.append('gpu-closed'))
        def open_cpu(*args):
            if fail:raise RuntimeError('fixture CPU failure')
            events.append('cpu-opened')
            backend=SimpleNamespace(candidate=SimpleNamespace(backend='cpu'),fingerprint='cpu-fp',read_many=lambda images:(batches.append(images) or ['cpu']*len(images)),close=lambda:events.append('cpu-closed'))
            return backend,{'execution':{'backend':'cpu','device':'cpu'}}
        item.open_ocr=open_cpu
        return item,events,batches

    def test_auto_reads_the_whole_batch_again_on_a_temporary_cpu_backend(self):
        item,events,batches=self.worker();images=['first','long','third']
        self.assertEqual(item.read_many(images),['cpu']*3)
        self.assertEqual(batches,[images])
        self.assertEqual(events,['cpu-opened','cpu-closed'],'the CPU backend is closed after the batch; the GPU one is not')

    def test_the_gpu_backend_stays_for_the_next_request(self):
        item,events,_=self.worker()
        item.read_many(['long'])
        self.assertEqual(item.read_many(['short']),['gpu'])
        self.assertEqual(item.info['execution']['device'],'dml','the session device does not change')

    def test_each_batch_reports_the_device_that_read_it(self):
        item,_,_=self.worker()
        results,info=item.read_many_with_info(['long'])
        self.assertEqual(results,['cpu'])
        self.assertEqual(info['execution']['device'],'cpu')
        self.assertTrue(info.get('fallbackReason'),'a reason comes with the CPU reading')
        results,info=item.read_many_with_info(['short'])
        self.assertEqual(results,['gpu'])
        self.assertEqual(info['execution']['device'],'dml')
        self.assertFalse(info.get('fallbackReason'))

    def test_the_reported_info_is_a_copy_of_that_batch(self):
        item,_,_=self.worker()
        _,first=item.read_many_with_info(['long'])
        item.read_many_with_info(['short'])
        self.assertEqual(first['execution']['device'],'cpu','a later batch does not change what an earlier one reported')

    def test_manual_gpu_never_silently_switches_to_cpu(self):
        item,events,batches=self.worker('gpu')
        with self.assertRaisesRegex(ValueError,'GPU'):item.read_many(['long'])
        self.assertEqual(events,[]);self.assertEqual(batches,[])

    def test_a_cpu_backend_that_cannot_open_fails_only_that_request(self):
        item,events,_=self.worker(fail=True)
        with self.assertRaises(Exception):item.read_many(['long'])
        self.assertIsNone(item.failure,'the session is not broken')
        self.assertEqual(item.read_many(['short']),['gpu'])
        self.assertNotIn('gpu-closed',events)

    def test_auto_switches_to_cpu_permanently_when_gpu_is_unavailable(self):
        item,events,batches=self.worker(unavailable=True);images=['first','lost','third']
        results,info=item.read_many_with_info(images)
        self.assertEqual(results,['cpu']*3)
        self.assertEqual(batches,[images])
        self.assertEqual(info['execution']['device'],'cpu')
        self.assertTrue(info.get('fallbackReason'))
        self.assertEqual(events,['cpu-opened','gpu-closed'])
        results2,info2=item.read_many_with_info(['short'])
        self.assertEqual(results2,['cpu'])
        self.assertEqual(batches,[images,['short']])
        self.assertEqual(events,['cpu-opened','gpu-closed'])
        self.assertEqual(info2['execution']['device'],'cpu')
        self.assertEqual(item.health()['execution']['device'],'cpu')
        self.assertTrue(item.health().get('fallbackReason'))

    def test_manual_gpu_propagates_backend_unavailable_without_opening_cpu(self):
        item,events,batches=self.worker('gpu',unavailable=True)
        with self.assertRaises(BackendUnavailable):item.read_many(['lost'])
        self.assertEqual(events,[]);self.assertEqual(batches,[])

    def test_auto_keeps_gpu_when_cpu_fallback_cannot_open(self):
        item,events,_=self.worker('auto',fail=True,unavailable=True)
        with self.assertRaises(RuntimeError):item.read_many(['lost'])
        self.assertNotIn('gpu-closed',events)
        self.assertEqual(item.read_many(['short']),['gpu'])
        self.assertIn('gpu-read',events)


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
