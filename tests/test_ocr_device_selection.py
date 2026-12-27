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

    def test_explicit_gpu_refused_when_directml_provider_or_adapters_missing(self):
        cases = (
            ('missing_directml_provider', [adapter(0, 'intel', dedicated=4 << 30)], ['CPUExecutionProvider']),
            ('missing_all_adapters', [], ['DmlExecutionProvider', 'CPUExecutionProvider']),
            (
                'only_software_and_unknown_adapters',
                [adapter(0, 'intel', software=True), adapter(1, 'other', dedicated=4 << 30)],
                ['DmlExecutionProvider', 'CPUExecutionProvider'],
            ),
        )
        for model in ('nar-r16', 'charspot-small'):
            for label, adapters, providers in cases:
                with self.subTest(model=model, case=label):
                    self.assertEqual(device_candidates(model, 'gpu', adapters, [], providers), [])
                    opened = []
                    with self.assertRaises(BackendSelectionError) as ctx:
                        select_backend(
                            model, 'gpu', adapters, [], providers,
                            lambda d: (opened.append((d.backend, d.device_index)) or Worker()),
                        )
                    self.assertEqual(opened, [])
                    self.assertTrue(ctx.exception.attempts)

    def test_auto_tries_usable_adapters_largest_memory_first_before_cpu(self):
        adapters = [
            adapter(0, 'intel', dedicated=2 << 30),
            adapter(1, 'amd', dedicated=8 << 30),
        ]
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']

        tried = []
        created = {}

        def first_fails_factory(device):
            if tried:
                self.assertTrue(created[tried[-1]].closed)
            key = (device.backend, device.device_index)
            tried.append(key)
            failure = (
                BackendUnavailable(f'preflight failed on adapter {device.device_index}')
                if device.backend == 'directml' and device.device_index == 1
                else None
            )
            worker = Worker(failure)
            created[key] = worker
            return worker

        actual, info = select_backend('nar-r16', 'auto', adapters, [], providers, first_fails_factory)
        self.assertEqual(tried, [('directml', 1), ('directml', 0)])
        self.assertIs(actual, created[('directml', 0)])
        self.assertTrue(created[('directml', 1)].closed)
        self.assertFalse(actual.closed)
        self.assertEqual(actual.preflight_count, 1)
        self.assertEqual(info['selected']['backend'], 'directml')
        self.assertEqual(info['selected']['deviceIndex'], 0)
        self.assertEqual(info['selected']['vendor'], 'intel')
        self.assertFalse(info['fallbackToCPU'])
        self.assertIsNone(info['fallbackReason'])
        self.assertEqual([f['deviceIndex'] for f in info['fallbacks']], [1])

        tried_all = []
        created_all = {}

        def all_gpus_fail_factory(device):
            if tried_all:
                self.assertTrue(created_all[tried_all[-1]].closed)
            key = (device.backend, device.device_index)
            tried_all.append(key)
            failure = BackendUnavailable(f'failed {device.device_index}') if device.backend == 'directml' else None
            worker = Worker(failure)
            created_all[key] = worker
            return worker

        cpu_actual, cpu_info = select_backend('nar-r16', 'auto', adapters, [], providers, all_gpus_fail_factory)
        self.assertEqual(tried_all, [('directml', 1), ('directml', 0), ('cpu', 0)])
        self.assertIs(cpu_actual, created_all[('cpu', 0)])
        self.assertTrue(created_all[('directml', 1)].closed)
        self.assertTrue(created_all[('directml', 0)].closed)
        self.assertFalse(cpu_actual.closed)
        self.assertEqual(cpu_info['selected']['backend'], 'cpu')
        self.assertTrue(cpu_info['fallbackToCPU'])
        self.assertEqual([f['deviceIndex'] for f in cpu_info['fallbacks']], [1, 0])

    def test_two_cards_with_same_name_and_vendor_are_both_candidates_and_both_tried(self):
        cards = [
            {
                'index': 0, 'vendor': 'amd', 'name': 'Radeon RX', 'software': False,
                'luid': '00000000:00000000', 'dedicatedVideoBytes': 8 << 30,
            },
            {
                'index': 1, 'vendor': 'amd', 'name': 'Radeon RX', 'software': False,
                'luid': '00000000:00000001', 'dedicatedVideoBytes': 8 << 30,
            },
        ]
        providers = ['DmlExecutionProvider', 'CPUExecutionProvider']

        candidates = device_candidates('nar-r16', 'gpu', cards, [], providers)
        self.assertEqual(
            [(c.backend, c.device_index, c.vendor, c.name, c.identity) for c in candidates],
            [
                ('directml', 0, 'amd', 'Radeon RX', 'dxgi:00000000:00000000'),
                ('directml', 1, 'amd', 'Radeon RX', 'dxgi:00000000:00000001'),
            ],
        )

        opened = []
        workers = {}

        def second_card_works(device):
            opened.append((device.backend, device.device_index))
            failure = BackendUnavailable('card 0 broken') if device.device_index == 0 else None
            worker = Worker(failure)
            workers[device.device_index] = worker
            return worker

        actual, info = select_backend('nar-r16', 'gpu', cards, [], providers, second_card_works)
        self.assertEqual(opened, [('directml', 0), ('directml', 1)])
        self.assertIs(actual, workers[1])
        self.assertTrue(workers[0].closed)
        self.assertFalse(workers[1].closed)
        self.assertEqual(info['selected']['deviceIndex'], 1)
        self.assertEqual([f['deviceIndex'] for f in info['fallbacks']], [0])

        failed_indices = []
        failed_workers = {}

        def both_fail(device):
            failed_indices.append(device.device_index)
            worker = Worker(BackendUnavailable(f'card {device.device_index} broken'))
            failed_workers[device.device_index] = worker
            return worker

        with self.assertRaises(BackendSelectionError) as ctx:
            select_backend('nar-r16', 'gpu', cards, [], providers, both_fail)
        self.assertEqual(failed_indices, [0, 1])
        self.assertEqual([a['deviceIndex'] for a in ctx.exception.attempts], [0, 1])
        self.assertTrue(all(w.closed for w in failed_workers.values()))


if __name__=='__main__':
    unittest.main()
