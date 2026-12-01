"""Private HW16 proof-boundary controls: no device, FFmpeg or decoder execution."""
import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('private_hw16', Path(__file__).with_name('transport_decode_inventory.py'))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
base = module.base


def verified_case():
    frames = [{'source_pts_ns': n * 1000, 'pts_ns': n * 1000, 'duration_ns': 1000,
               'width': 4, 'height': 4, 'stride': 16, 'bytes': 64, 'opaque': True} for n in range(16)]
    return {'case_id': module.CYCLE_4K, 'decode': 'ok', 'integrity': 'verified', 'media_sha256': 'media',
            'prefix': {'frames': frames, 'info': {'width': 4, 'height': 4, 'codec': 'h264', 'color_assumptions': []}},
            'frame_artifacts': [{'sha256': str(n)} for n in range(16)],
            'supervision': {'process_counters': {'owners': {'77:1234': {
                'pid': 77, 'starttime_ticks': 1234, 'executable': '/usr/bin/ffmpeg',
                'drm': {'positive_samples': 1}}}}}}


class HardwareQualityTests(unittest.TestCase):
    def test_exact16_quality_and_native_witness_are_both_required(self):
        reference = verified_case()
        result = copy.deepcopy(reference)
        self.assertEqual(module.verify_hw16(result, reference)['status'], 'HW_PASS')
        result['supervision']['process_counters']['owners'] = {}
        self.assertEqual(module.verify_hw16(result, reference)['status'], 'UNKNOWN')
        for field in ('rgba', 'pts', 'info', 'media'):
            result = copy.deepcopy(reference)
            if field == 'rgba':
                result['frame_artifacts'][3]['sha256'] = 'changed'
            elif field == 'pts':
                result['prefix']['frames'][3]['source_pts_ns'] += 1
            elif field == 'info':
                result['prefix']['info']['color_assumptions'] = ['changed']
            else:
                result['media_sha256'] = 'changed'
            with self.subTest(field=field):
                self.assertEqual(module.verify_hw16(result, reference)['status'], 'FAILED')
        result = copy.deepcopy(reference)
        result['prefix']['frames'].pop()
        self.assertEqual(module.verify_hw16(result, reference)['status'], 'FAILED')
        self.assertEqual(module.verify_hw16(result, reference)['reason'], 'hardware_exact16')

    def test_reference_is_hash_pinned_complete43_and_unique(self):
        import time
        records = [{'case_id': f'{n:024x}'} for n in range(42)] + [verified_case()]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'reference.json'
            for defect in ('none', 'wrong_hash', 'incomplete', 'duplicate', 'count'):
                receipt = {'complete': True, 'results': copy.deepcopy(records)}
                if defect == 'incomplete':
                    receipt['complete'] = False
                elif defect == 'duplicate':
                    receipt['results'][1]['case_id'] = receipt['results'][0]['case_id']
                elif defect == 'count':
                    receipt['results'].pop(0)
                raw = json.dumps(receipt).encode()
                path.write_bytes(raw)
                pinned = 'wrong' if defect == 'wrong_hash' else hashlib.sha256(raw).hexdigest()
                with self.subTest(defect=defect), mock.patch.object(module, 'HW_REFERENCE_SHA256', pinned):
                    if defect == 'none':
                        self.assertEqual(module.hw_reference(path, time.monotonic() + 3, [1024**2])['case_id'], module.CYCLE_4K)
                    else:
                        with self.assertRaises(base.InventoryError):
                            module.hw_reference(path, time.monotonic() + 3, [1024**2])


class DrmWitnessTests(unittest.TestCase):
    def entries(self, values):
        context = mock.MagicMock()
        context.__enter__.return_value = iter(values)
        return context

    def entry(self, mode, rdev):
        return SimpleNamespace(stat=mock.Mock(return_value=SimpleNamespace(st_mode=mode, st_rdev=rdev)))

    def test_character_type_and_exact_major_minor_required(self):
        cases = ((stat.S_IFREG, os.makedev(226, 128), False),
                 (stat.S_IFCHR, os.makedev(226, 129), False),
                 (stat.S_IFCHR, os.makedev(226, 128), True))
        for mode, device, expected in cases:
            with self.subTest(mode=mode, device=device), mock.patch.object(base.os, 'scandir', return_value=self.entries([self.entry(mode, device)])):
                self.assertEqual(base.drm_render_witness(Path('/unused'))['renderD128_observed'], expected)

    def test_fd_work_bound_and_errors_remain_explicit(self):
        entries = [self.entry(stat.S_IFREG, 0) for _ in range(129)]
        with mock.patch.object(base.os, 'scandir', return_value=self.entries(entries)):
            result = base.drm_render_witness(Path('/unused'))
        self.assertEqual(result['scanned_fds'], 128)
        self.assertTrue(result['overflow'])
        self.assertEqual(sum(e.stat.call_count for e in entries), 128)
        with mock.patch.object(base.os, 'scandir', side_effect=OSError('unavailable')):
            result = base.drm_render_witness(Path('/unused'))
        self.assertTrue(result['unknown'])
        self.assertFalse(result['renderD128_observed'])
        broken = SimpleNamespace(stat=mock.Mock(side_effect=OSError('closed fd')))
        with mock.patch.object(base.os, 'scandir', return_value=self.entries([broken])):
            result = base.drm_render_witness(Path('/unused'))
        self.assertTrue(result['unknown'])
        self.assertFalse(result['renderD128_observed'])

    def test_pid_replacement_after_fd_scan_cannot_credit_native_owner(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            proc = root / '77'
            proc.mkdir()
            fields = ['0'] * 20
            fields[1], fields[19] = '88', '1234'
            (proc / 'stat').write_text('77 (owned ffmpeg) ' + ' '.join(fields))
            (proc / 'io').write_text('rchar: 10\nwchar: 20\n')
            owned = {77: {'starttime_ticks': 1234, 'parent_pid': 88, 'executable': '/usr/bin/ffmpeg'}}
            counters = {'owners': {}, 'unknown_samples': 0, 'incomplete_owner_overflow': False}
            def replace_after_scan(_proc):
                fields[19] = '9999'
                (proc / 'stat').write_text('77 (replacement) ' + ' '.join(fields))
                return {'renderD128_observed': True, 'unknown': False, 'overflow': False, 'scanned_fds': 1}
            with mock.patch.object(base, 'Path', side_effect=lambda path: root / path.rsplit('/', 1)[1]), \
                    mock.patch.object(base.os, 'readlink', return_value='/usr/bin/ffmpeg'), \
                    mock.patch.object(base, 'drm_render_witness', side_effect=replace_after_scan) as scan:
                base.sample_process_counters([77], counters, owned)
            scan.assert_called_once()
            self.assertEqual(counters['owners'], {})
            self.assertEqual(counters['unknown_samples'], 1)


class FiniteReportTests(unittest.TestCase):
    def setUp(self):
        base.CANCELLED = False
        base.TERMINAL_REASON = None

    def tearDown(self):
        base.CANCELLED = False
        base.TERMINAL_REASON = None

    def drive_main(self, directory, *, version_failure=False):
        import sys
        root = Path(directory)
        records = [{'case_id': f'{n:024x}', 'classification': 'video'} for n in range(42)]
        records.append({'case_id': module.CYCLE_4K, 'classification': 'video'})
        raw = json.dumps({'entries': records}).encode()
        inventory = root / 'inventory.json'
        inventory.write_bytes(raw)
        tool = root / 'tool'
        tool.write_bytes(b'mocked executable identity, never run')
        output = root / 'output'
        argv = ['decode_inventory.py', '--inventory', str(inventory), '--inventory-sha256', hashlib.sha256(raw).hexdigest(),
                '--decoder', str(tool), '--reference-receipt', 'unused-mocked-reference',
                '--expected-video-count', '43', '--output', str(output)]
        original_open = base.secure_open
        def open_tool(path):
            return original_open(tool if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
        candidate = verified_case()
        candidate['prefix']['frames'].pop()
        candidate['frame_artifacts'].pop()
        candidate['prefix']['eof_observed'] = True
        version_results = [(0, b'mocked ffprobe version', b''),
                           (1, b'', b'mocked ffmpeg version failure') if version_failure else (0, b'mocked ffmpeg version', b'')]
        with mock.patch.object(sys, 'argv', argv), mock.patch.dict(os.environ, {}, clear=False), \
                mock.patch.object(base, 'secure_open', side_effect=open_tool), \
                mock.patch.object(base, 'run_owned', side_effect=version_results) as external, \
                mock.patch.object(module, 'hw_reference', return_value=verified_case()):
            if version_failure:
                code = module.main()
            else:
                with mock.patch.object(module, 'decode_case', return_value=candidate) as decoded:
                    code = module.main()
                    self.assertEqual(decoded.call_count, 1)
            self.assertEqual(external.call_count, 2, 'only mocked tool-version calls, no decoder/GPU')
        self.assertEqual(code, 2)
        receipt = json.loads((output / 'receipt.json').read_text())
        per_case = json.loads((output / (module.CYCLE_4K + '.json')).read_text())
        self.assertEqual(receipt['denominator'], 1)
        self.assertEqual(receipt['all_video_denominator'], 43)
        self.assertFalse(receipt['complete'])
        self.assertEqual(receipt['results'], [per_case])
        return receipt, per_case

    def test_verified15_plus_eof_saves_failed_case_and_aggregate(self):
        with tempfile.TemporaryDirectory() as directory:
            receipt, case = self.drive_main(directory)
        self.assertEqual(case['decode'], 'ok')
        self.assertTrue(case['prefix']['eof_observed'])
        self.assertEqual(case['hardware_verification']['status'], 'FAILED')
        self.assertEqual(case['hardware_verification']['reason'], 'hardware_exact16')
        self.assertIsNone(receipt['tool_setup_error'])

    def test_ffmpeg_version_failure_saves_not_run_case_and_incomplete_aggregate(self):
        with tempfile.TemporaryDirectory() as directory:
            receipt, case = self.drive_main(directory, version_failure=True)
        self.assertEqual(case['decode'], 'not_run')
        self.assertEqual(case['hardware_verification']['status'], 'FAILED')
        self.assertIn('tool_version_failed', receipt['tool_setup_error'])
        self.assertEqual(receipt['tool_integrity_error'], 'tool_setup_incomplete')


# Full-cycle records are literal integer60Hz policy facts; no decoder/reference tool.
def full_cycle_case(hardware=False):
    records = [{'index': n, 'source_pts_ns': n * 1_000_000_000 // 60, 'pts_ns': n * 1_000_000_000 // 60,
                'duration_ns': 16_666_666, 'width': 3840, 'height': 2160, 'stride': 15360,
                'bytes': 33177600, 'opaque': True, 'sha256': f'{n:064x}'} for n in range(480)]
    artifacts = [{'file': f'frame-{n:02}.rgba', 'sha256': records[n]['sha256'], 'bytes': 33177600} for n in range(16)]
    count = 2 if hardware else 1
    result = {'case_id': module.CYCLE_4K, 'decode': 'ok', 'integrity': 'verified', 'media_sha256': 'same-media',
              'prefix': {'info': {'width': 3840, 'height': 2160, 'codec': 'h264', 'color_assumptions': []},
                         'stop': {'status': 'joined_child_empty', 'children_after': []},
                         'loops': [{'actual_eof': True, 'children_before_restart': [], 'frame_count': 480} for _ in range(count)]},
              'cycles': {'loops': [{'frames': copy.deepcopy(records), 'frame_artifacts': copy.deepcopy(artifacts),
                                     'cycle_duration_ns': 7999999999} for _ in range(count)]},
              'supervision': {'process_counters': {'owners': {f'{n}:10': {'pid': n, 'starttime_ticks': 10,
                  'executable': '/usr/bin/ffmpeg', 'drm': {'positive_samples': 2}} for n in (77, 78)}}}}
    return result


def full_cycle_b3(result):
    return {'case_id': module.CYCLE_4K, 'decode': 'ok', 'integrity': 'verified', 'media_sha256': result['media_sha256'],
            'prefix': {'frames': copy.deepcopy(result['cycles']['loops'][0]['frames'][:16]), 'info': copy.deepcopy(result['prefix']['info'])},
            'frame_artifacts': copy.deepcopy(result['cycles']['loops'][0]['frame_artifacts'])}


class FullCycleProofTests(unittest.TestCase):
    def setUp(self):
        base.TERMINAL_REASON = None
        base.CANCELLED = False

    def tearDown(self):
        base.TERMINAL_REASON = None
        base.CANCELLED = False

    def test_all480_and_two480_sequences_not_only_prefix(self):
        cpu = full_cycle_case()
        old = copy.deepcopy(cpu['cycles']['loops'][0]['frames'])
        b3 = full_cycle_b3(cpu)
        self.assertEqual(module.verify_full_cycles(cpu, b3, old, None, 'cpu-reference')['status'], 'CPU_REFERENCE_PASS')
        hw = full_cycle_case(True)
        self.assertEqual(module.verify_full_cycles(hw, b3, old, cpu, 'hardware')['status'], 'HW_CYCLES_PASS')
        for field in ('sha256', 'source_pts_ns'):
            broken = copy.deepcopy(hw)
            broken['cycles']['loops'][1]['frames'][479][field] = 'f' * 64 if field == 'sha256' else 123
            with self.subTest(field=field), self.assertRaisesRegex(base.InventoryError, 'cycle_exact_mismatch:479:'):
                module.verify_full_cycles(broken, b3, old, cpu, 'hardware')

    def test_count_eof_owner_cleanup_barriers(self):
        cpu = full_cycle_case()
        b3 = full_cycle_b3(cpu)
        old = cpu['cycles']['loops'][0]['frames']
        for count in (479, 481):
            hw = full_cycle_case(True)
            records = hw['cycles']['loops'][0]['frames']
            if count == 479:
                records.pop()
            else:
                records.append(copy.deepcopy(records[-1]))
            with self.subTest(count=count), self.assertRaisesRegex(base.InventoryError, 'cycle_exact480'):
                module.verify_full_cycles(hw, b3, old, cpu, 'hardware')
        hw = full_cycle_case(True)
        hw['prefix']['loops'][0]['actual_eof'] = False
        with self.assertRaisesRegex(base.InventoryError, 'actual_eof_count'):
            module.verify_full_cycles(hw, b3, old, cpu, 'hardware')
        hw = full_cycle_case(True)
        hw['supervision']['process_counters']['owners']['78:10']['drm']['positive_samples'] = 0
        self.assertEqual(module.verify_full_cycles(hw, b3, old, cpu, 'hardware')['status'], 'UNKNOWN')
        for restart in (True, False):
            hw = full_cycle_case(True)
            if restart:
                hw['prefix']['loops'][0]['children_before_restart'] = [999]
            else:
                hw['prefix']['stop']['children_after'] = [999]
            with self.subTest(restart=restart), self.assertRaises(base.RetirementError):
                module.verify_full_cycles(hw, b3, old, cpu, 'hardware')

    def test_external_cpu_reference_pins_and_eof_are_required(self):
        import time
        cpu = full_cycle_case()
        cpu['cycle_verification'] = {'status': 'CPU_REFERENCE_PASS'}
        receipt = {'complete': True, 'cycle_source': 'cpu-reference', 'denominator': 1,
                   'all_video_denominator': 43, 'results': [cpu], 'decoder_sha256': 'accepted-elf', 'expected_decoder_sha256': 'accepted-elf',
                   **{key: True for key in ('references_unchanged', 'decoder_unchanged', 'ffprobe_unchanged', 'ffprobe_path_unchanged',
                                            'ffmpeg_unchanged', 'self_unchanged', 'helper_unchanged', 'runner_unchanged')}}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'accepted.json'
            for defect in ('none', 'wrongpin', 'eof', 'count', 'incomplete'):
                current = copy.deepcopy(receipt)
                if defect == 'eof':
                    current['results'][0]['prefix']['loops'][0]['actual_eof'] = False
                elif defect == 'count':
                    current['results'][0]['cycles']['loops'][0]['frames'].pop()
                elif defect == 'incomplete':
                    current['complete'] = False
                raw = json.dumps(current).encode()
                path.write_bytes(raw)
                digest = '0' * 64 if defect == 'wrongpin' else hashlib.sha256(raw).hexdigest()
                with self.subTest(defect=defect):
                    if defect == 'none':
                        result, pin = module.load_cpu_reference(path, digest, time.monotonic() + 3, [1024**2])
                        self.assertEqual(len(result['cycles']['loops'][0]['frames']), 480)
                        path.write_bytes(raw + b' ')
                        with self.assertRaisesRegex(base.InventoryError, 'postcheck_changed'):
                            module.recheck_pin(pin, time.monotonic() + 3, [1024**2])
                    else:
                        with self.assertRaises(base.InventoryError):
                            module.load_cpu_reference(path, digest, time.monotonic() + 3, [1024**2])

    def test_cycle_main_tail_mismatch_persists_incomplete_single_case(self):
        import sys
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            entries = [{'case_id': f'{n:024x}', 'classification': 'video'} for n in range(42)]
            entries.append({'case_id': module.CYCLE_4K, 'classification': 'video'})
            raw = json.dumps({'entries': entries}).encode()
            inventory = root / 'inventory.json'
            inventory.write_bytes(raw)
            tool = root / 'mock-tool'
            tool.write_bytes(b'never executed')
            out = root / 'out'
            cpu = full_cycle_case()
            hw = full_cycle_case(True)
            hw['cycles']['loops'][1]['frames'][479]['sha256'] = 'f' * 64
            original_open = base.secure_open
            def open_tool(path):
                return original_open(tool if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
            argv = ['cycle_profile.py', '--inventory', str(inventory), '--inventory-sha256', hashlib.sha256(raw).hexdigest(),
                    '--decoder', str(tool), '--expected-video-count', '43', '--reference-receipt', 'mock-b3',
                    '--reference-cycle-facts', 'mock-old480', '--cycle-source', 'hardware', '--timeout', '90',
                    '--cpu-reference-receipt', 'mock-cpu', '--cpu-reference-sha256', '1' * 64,
                    '--expected-decoder-sha256', hashlib.sha256(tool.read_bytes()).hexdigest(), '--output', str(out)]
            with mock.patch.object(sys, 'argv', argv), mock.patch.dict(os.environ, {}, clear=False), \
                    mock.patch.object(base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(base, 'run_owned', return_value=(0, b'mocked version', b'')) as native, \
                    mock.patch.object(module, 'hw_reference', return_value=full_cycle_b3(cpu)), \
                    mock.patch.object(module, 'read_pinned', return_value=(b'', {})), \
                    mock.patch.object(module, 'load_cycle_facts', return_value=(cpu['cycles']['loops'][0]['frames'], {})), \
                    mock.patch.object(module, 'load_cpu_reference', return_value=(cpu, {})), \
                    mock.patch.object(module, 'recheck_pin'), \
                    mock.patch.object(module, 'decode_case', return_value=hw) as decoded:
                self.assertEqual(module.main(cycle_mode=True, diagnostic_4k=True), 2)
                self.assertEqual(native.call_count, 2, 'mocked versions only, no hardware process')
                self.assertEqual(decoded.call_count, 1)
                self.assertEqual(decoded.call_args.kwargs['cycle_source'], 'hardware')
            saved = json.loads((out / 'receipt.json').read_text())
            self.assertEqual(saved['denominator'], 1)
            self.assertEqual(saved['all_video_denominator'], 43)
            self.assertFalse(saved['complete'])
            self.assertIn('479:sha256', saved['results'][0]['cycle_verification']['reason'])
            self.assertEqual(json.loads((out / (module.CYCLE_4K + '.json')).read_text()), saved['results'][0])


if __name__ == '__main__':
    unittest.main()
