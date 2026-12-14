"""Routing and failure semantics; GPU inference is checked separately on physical hardware."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'reader'))
from ocr_device_selection import BackendUnavailable, BackendSelectionError, device_candidates, select_backend


def adapter(index, vendor, *, software=False, dedicated=0):
    return {'index': index, 'vendor': vendor, 'name': vendor, 'software': software,
            'luid': f'00000000:{index:08x}', 'dedicatedVideoBytes': dedicated}


class Worker:
    def __init__(self, failure=None):
        self.failure, self.closed, self.preflight_count = failure, False, 0

    def preflight(self):
        self.preflight_count += 1
        if self.failure:
            raise self.failure

    def close(self):
        self.closed = True


class DeviceSelectionTests(unittest.TestCase):
    def test_hybrid_laptop_preserves_cuda_and_dxgi_namespaces(self):
        devices = device_candidates('charspot-small', 'gpu', [adapter(0,'intel'), adapter(1,'nvidia')],
                                    [{'index': 0,'vendor':'nvidia','name':'RTX','uuid':'gpu-a'}], ['DmlExecutionProvider'])
        self.assertEqual([(d.backend,d.device_index) for d in devices], [('cuda-native',0),('directml',0),('directml',1)])
        self.assertEqual(devices[0].identity, 'cuda:gpu-a')
        other = device_candidates('nar-r16', 'gpu', [adapter(0,'nvidia'), adapter(1,'amd')], [], ['DmlExecutionProvider'])
        self.assertEqual([(d.backend,d.device_index) for d in other], [('directml',0),('directml',1)])

    def test_nvidia_directml_remains_a_candidate_when_native_runtime_is_missing(self):
        devices=device_candidates('nar-r16','gpu',[adapter(0,'intel'),adapter(1,'nvidia',dedicated=8<<30)],[],['DmlExecutionProvider'])
        self.assertEqual([(d.backend,d.device_index) for d in devices],[('directml',1),('directml',0)])

    def test_intel_and_amd_use_identical_shared_backend(self):
        devices = device_candidates('nar-r16','gpu',[adapter(0,'intel'),adapter(1,'amd',dedicated=8<<30)],[],['DmlExecutionProvider'])
        self.assertEqual([d.backend for d in devices], ['directml','directml'])
        self.assertEqual([d.vendor for d in devices], ['amd','intel'])

    def test_software_and_unknown_adapters_are_not_gpu_candidates(self):
        devices = device_candidates('charspot-small','auto',[adapter(0,'amd',software=True),adapter(1,'other')],[],['DmlExecutionProvider'])
        self.assertEqual([d.backend for d in devices], ['cpu'])

    def test_cpu_choice_never_initializes_gpu(self):
        seen=[]
        backend, result=select_backend('charspot-small','cpu',[adapter(0,'intel')],[],['DmlExecutionProvider'],lambda d:(seen.append(d.backend) or Worker()))
        self.assertEqual(seen,['cpu'])
        self.assertFalse(result['fallbackToCPU'])
        self.assertIsNone(result['fallbackReason'])
        self.assertEqual(backend.preflight_count,1)

    def test_failed_cuda_preflight_closes_before_trying_shared_gpu(self):
        failed=Worker(BackendUnavailable('Unsupported CUDA device'));shared=Worker()
        def factory(device):
            if device.backend=='cuda-native':return failed
            self.assertTrue(failed.closed)
            return shared
        actual, info=select_backend('charspot-small','auto',[adapter(0,'intel')],
                                   [{'index':0,'vendor':'nvidia','name':'RTX'}],['DmlExecutionProvider'],factory)
        self.assertIs(actual,shared)
        self.assertEqual(info['selected']['backend'],'directml')
        self.assertEqual(len(info['fallbacks']),1)
        self.assertFalse(shared.closed)

    def test_explicit_gpu_never_falls_back_to_cpu(self):
        calls=[]
        def factory(device):
            calls.append(device.backend)
            raise BackendUnavailable('GPU incompatible')
        with self.assertRaises(BackendSelectionError):
            select_backend('nar-r16','gpu',[adapter(0,'intel')],[],['DmlExecutionProvider'],factory)
        self.assertEqual(calls,['directml'])

    def test_auto_fallback_is_reported(self):
        workers=[]
        def factory(device):
            worker=Worker(BackendUnavailable('driver failed') if device.backend=='directml' else None)
            workers.append(worker)
            return worker
        _,info=select_backend('nar-r16','auto',[adapter(0,'amd')],[],['DmlExecutionProvider'],factory)
        self.assertTrue(info['fallbackToCPU'])
        self.assertIn('CPU',info['fallbackReason'])
        self.assertTrue(workers[0].closed)

    def test_registered_provider_without_hardware_does_not_select_gpu(self):
        _,info=select_backend('charspot-small','auto',[],[],['DmlExecutionProvider'],lambda d:Worker())
        self.assertEqual(info['selected']['backend'],'cpu')
        self.assertTrue(info['fallbackReason'])

    def test_corrupt_assets_and_programming_errors_do_not_become_cpu_fallback(self):
        bad=Worker(ValueError('weight hash mismatch'))
        with self.assertRaisesRegex(ValueError,'hash mismatch'):
            select_backend('nar-r16','auto',[adapter(0,'intel')],[],['DmlExecutionProvider'],lambda d:bad)
        self.assertTrue(bad.closed)

    def test_missing_gpu_fails_with_actionable_reason(self):
        with self.assertRaisesRegex(BackendSelectionError,'GPU'):
            select_backend('nar-r16','gpu',[],[],[],lambda d:self.fail('Factory should not run'))

    def test_unknown_model_and_malformed_indices_fail_before_loading(self):
        with self.assertRaises(ValueError):
            device_candidates('custom-code','auto',[],[],[])
        with self.assertRaises(ValueError):
            device_candidates('nar-r16','gpu',[adapter(True,'intel')],[],['DmlExecutionProvider'])


if __name__=='__main__':
    unittest.main()
