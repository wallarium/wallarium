"""Counter identity/unknown controls; no decoder, media or native services."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('profile_inventory', Path(__file__).with_name('inventory.py'))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class CounterTests(unittest.TestCase):
    def test_sample_delta_is_pinned_to_starttime_and_executable(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            proc = root / '77'
            proc.mkdir()
            fields = ['0'] * 20
            fields[11], fields[12], fields[19] = '10', '20', '1234'
            fields[1] = '88'
            (proc / 'stat').write_text('77 (name with spaces) ' + ' '.join(fields))
            (proc / 'io').write_text('rchar: 100\nwchar: 200\n')
            records = {'owners': {}, 'unknown_samples': 0, 'incomplete_owner_overflow': False}
            ownership = {77: {'starttime_ticks': 1234, 'parent_pid': 88, 'executable': '/owned/ffmpeg'}}
            with mock.patch.object(module, 'Path', side_effect=lambda p: root / p.rsplit('/', 1)[1]), mock.patch.object(module.os, 'readlink', return_value='/owned/ffmpeg'):
                module.sample_process_counters([77], records, ownership)
                fields[11] = '14'
                (proc / 'stat').write_text('77 (name with spaces) ' + ' '.join(fields))
                (proc / 'io').write_text('rchar: 300\nwchar: 500\n')
                module.sample_process_counters([77], records, ownership)
                with mock.patch.object(module.os, 'readlink', return_value='/changed/image'):
                    module.sample_process_counters([77], records, ownership)
                module.sample_process_counters([999], records, ownership)
            owner = records['owners']['77:1234']
            self.assertEqual(owner['delta']['user_ticks'], 4)
            self.assertEqual(owner['delta']['rchar'], 200)
            self.assertEqual(owner['samples'], 2)
            self.assertEqual(records['unknown_samples'], 2)
            self.assertEqual(owner['executable'], '/owned/ffmpeg')

    def test_overflow_is_explicit_not_full_attribution(self):
        records = {'owners': {}, 'unknown_samples': 0, 'incomplete_owner_overflow': False}
        with mock.patch.object(module, 'Path', side_effect=FileNotFoundError):
            module.sample_process_counters(list(range(17)), records, {})
        self.assertTrue(records['incomplete_owner_overflow'])
        self.assertEqual(records['unknown_samples'], 16)

    def test_pid_replacement_after_owned_census_is_unknown(self):
        import os
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            proc = root / '77'
            (proc / 'task').mkdir(parents=True)
            fields = ['0'] * 20
            fields[1], fields[19] = str(os.getpid()), '1234'
            (proc / 'stat').write_text('77 (owned helper) ' + ' '.join(fields))
            (proc / 'status').write_text('VmRSS: 1 kB\n')
            (proc / 'io').write_text('rchar: 100\nwchar: 200\n')
            ownership = {}
            records = {'owners': {}, 'unknown_samples': 0, 'incomplete_owner_overflow': False}
            with mock.patch.object(module, 'Path', side_effect=lambda p: root / p.rsplit('/', 1)[1]), \
                    mock.patch.object(module.os, 'readlink', return_value='/owned/ffmpeg'), \
                    mock.patch.object(module._RUNNER, 'children', return_value=[]):
                _, pids = module.tree_rss(77, ownership)
                self.assertEqual(ownership[77]['starttime_ticks'], 1234)
                fields[19] = '9999'
                (proc / 'stat').write_text('77 (replacement) ' + ' '.join(fields))
                module.sample_process_counters(pids, records, ownership)
            self.assertEqual(records['owners'], {})
            self.assertEqual(records['unknown_samples'], 1)


class EntrypointTests(unittest.TestCase):
    def test_full43_inventory_dispatches_only_4k_case(self):
        import hashlib
        import json
        import sys
        import os
        decoder_spec = importlib.util.spec_from_file_location('profile_decoder', Path(__file__).with_name('decode_inventory.py'))
        decoder = importlib.util.module_from_spec(decoder_spec)
        decoder_spec.loader.exec_module(decoder)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            entries = [{'case_id': f'{i:024x}', 'classification': 'video'} for i in range(42)]
            entries.append({'case_id': decoder.CYCLE_4K, 'classification': 'video'})
            raw = json.dumps({'entries': entries}).encode()
            inventory = root / 'inventory.json'
            inventory.write_bytes(raw)
            tool = root / 'tool'
            tool.write_bytes(b'fixed mock tool identity')
            output = root / 'out'
            argv = ['cycle_profile.py', '--inventory', str(inventory), '--inventory-sha256', hashlib.sha256(raw).hexdigest(),
                    '--decoder', str(tool), '--expected-video-count', '43', '--output', str(output)]
            original_open = decoder.base.secure_open
            def open_tool(path):
                return original_open(tool if str(path) in ('/usr/bin/ffprobe', '/usr/bin/ffmpeg') else path)
            with mock.patch.object(sys, 'argv', argv), mock.patch.dict(os.environ, {}, clear=False), \
                    mock.patch.object(decoder.base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(decoder.base, 'run_owned', return_value=(0, b'mock version', b'')) as owned, \
                    mock.patch.object(decoder, 'decode_case', return_value={'decode': 'failed', 'integrity': 'unverified'}) as decode:
                self.assertEqual(decoder.main(cycle_mode=True, diagnostic_4k=True), 2)
            self.assertEqual(decode.call_count, 1)
            self.assertEqual(decode.call_args.args[0]['case_id'], decoder.CYCLE_4K)
            self.assertEqual(owned.call_count, 2, 'version calls only: no other case helper')
            receipt = json.loads((output / 'receipt.json').read_text())
            self.assertEqual(receipt['all_video_denominator'], 43)
            self.assertEqual(receipt['case_ids'], [decoder.CYCLE_4K])
            self.assertEqual(receipt['diagnostic_scope']['base_B2_denominator'], 6)
            self.assertFalse(receipt['complete'])

    def test_diagnostic_rejects_other_expected_count_before_open(self):
        import sys
        decoder_spec = importlib.util.spec_from_file_location('profile_decoder_reject', Path(__file__).with_name('decode_inventory.py'))
        decoder = importlib.util.module_from_spec(decoder_spec)
        decoder_spec.loader.exec_module(decoder)
        argv = ['cycle_profile.py', '--inventory', 'unused', '--inventory-sha256', 'unused',
                '--decoder', 'unused', '--expected-video-count', '42', '--output', 'unused']
        with mock.patch.object(sys, 'argv', argv), mock.patch.object(decoder.base, 'secure_open') as opened:
            with self.assertRaises(SystemExit):
                decoder.main(cycle_mode=True, diagnostic_4k=True)
            opened.assert_not_called()
