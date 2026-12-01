"""B1 CPU controls: no external corpus, GPU, audio or reference decoder."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest import mock

_SPEC = importlib.util.spec_from_file_location('decode_inventory', Path(__file__).with_name('decode_inventory.py'))
module = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(module)


class PrefixTests(unittest.TestCase):
    def setUp(self):
        module.base.TERMINAL_REASON = None
        module.base.CANCELLED = False

    def tearDown(self):
        module.base.TERMINAL_REASON = None
        module.base.CANCELLED = False

    def test_integer_packet_oracle_handles_negative_origin_reordering_and_no_duration_fallback(self):
        # Packet order is decode order; reference presentation order is sorted by
        # integer PTS. A non-integral timebase exposes negative Python // mistakes.
        oracle = {'facts': {'streams': [{'time_base': '1/3'}], 'packets': [
            {'pts': 0, 'duration': 1}, {'pts': -2, 'duration': 1}, {'pts': -1, 'duration': 1}]}}
        frames = [{'source_pts_ns': -666666666, 'pts_ns': 0, 'duration_ns': 333333333},
                  {'source_pts_ns': -333333333, 'pts_ns': 333333333, 'duration_ns': 333333333},
                  {'source_pts_ns': 0, 'pts_ns': 666666666, 'duration_ns': 333333333}]
        result = module.compare_timing(frames, oracle)
        self.assertEqual(result['status'], 'matched')
        frames[1]['source_pts_ns'] = -333333334
        self.assertEqual(module.compare_timing(frames, oracle)['status'], 'mismatch')
        frames[1]['source_pts_ns'] = -333333333
        frames[1]['duration_ns'] = 333333334
        self.assertEqual(module.compare_timing(frames, oracle)['status'], 'mismatch')
        del oracle['facts']['packets'][0]['duration']
        with self.assertRaisesRegex(module.base.InventoryError, 'duration'):
            module.compare_timing(frames, oracle)

    def test_decode_case_success_null_error_and_mutation_or_stop_failure(self):
        for mode in ('success', 'mutation', 'rebind', 'stop_failure', 'missing_error', 'backend_error', 'cleanup_error'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temp:
                module.base.TERMINAL_REASON = None
                root = Path(temp)
                media = root / 'clip'
                media.write_bytes(b'original media')
                case = {'case_id': 'b' * 24, 'entrypoint': 'clip', 'private_path': temp,
                        'content': {'files': [{'path': 'clip', 'status': 'HASHED',
                                              'sha256': hashlib.sha256(media.read_bytes()).hexdigest()}]}}
                output = root / 'frames'
                def fake_owned(argv, stdin, deadline, pass_fds=(), **kwargs):
                    self.assertTrue(kwargs['require_clean_exit'])
                    self.assertEqual(os.pread(stdin, 14, 0), b'original media')
                    kwargs['witness'].update(external_cleanup_needed=False)
                    if '-show_packets' in argv:
                        return 0, json.dumps({'streams': [{'time_base': '1/1000'}],
                                              'packets': [{'pts': -300, 'duration': 50}]}).encode(), b''
                    pixels = bytes([10, 20, 30, 255] * 4)
                    (Path(argv[1]) / 'frame-00.rgba').write_bytes(pixels)
                    payload = {'decode': 'ok', 'error': None, 'eof_observed': False,
                               'stop': {'status': 'failed' if mode == 'stop_failure' else 'joined_child_empty',
                                        'children_after': []},
                               'frames': [{'file': 'frame-00.rgba', 'width': 2, 'height': 2,
                                           'stride': 8, 'bytes': 16, 'source_pts_ns': -300000000,
                                           'pts_ns': 0, 'duration_ns': 50000000}]}
                    if mode == 'mutation':
                        media.write_bytes(b'replaced media')
                    if mode == 'rebind':
                        media.rename(root / 'retained-original')
                        media.write_bytes(b'original media')  # Same bytes, different path inode.
                    if mode == 'missing_error':
                        del payload['error']
                    if mode in ('backend_error', 'cleanup_error'):
                        payload['error'] = {'kind': 'cleanup' if mode == 'cleanup_error' else 'backend',
                                            'reason': 'contradictory success'}
                    return 0, json.dumps(payload).encode(), b''
                with mock.patch.object(module.base, 'run_owned', side_effect=fake_owned) as runner:
                    result = module.decode_case(case, 123, 456, output, time.monotonic() + 3,
                                                1, 10, [4096], [4096])
                    self.assertEqual(runner.call_count, 2)
                    if mode == 'success':
                        self.assertEqual(result['decode'], 'ok')
                        self.assertEqual(result['integrity'], 'verified')
                        self.assertEqual(result['timing']['status'], 'matched')
                        self.assertEqual(result['frame_artifacts'][0]['sha256'], hashlib.sha256(bytes([10,20,30,255] * 4)).hexdigest())
                    else:
                        self.assertEqual(result['decode'], 'failed')
                        expected = ('media_or_path_binding_changed' if mode in ('mutation', 'rebind') else
                                    'contradictory_prefix_success' if mode in ('missing_error', 'backend_error') else
                                    'prefix_stop_unconfirmed')
                        self.assertEqual(result['reason'], expected)
                    if mode in ('stop_failure', 'cleanup_error'):
                        again = module.decode_case(case, 123, 456, root / 'later', time.monotonic() + 3,
                                                   1, 10, [4096], [4096])
                        self.assertEqual(again['decode'], 'not_run')
                        self.assertEqual(runner.call_count, 2)

    def test_actual_raw_file_hash_shape_and_alpha_reject_mutated_bytes(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            pixels = bytes([1, 2, 3, 255] * 4)
            (directory / 'frame-00.rgba').write_bytes(pixels)
            payload = {'frames': [{'file': 'frame-00.rgba', 'width': 2, 'height': 2, 'stride': 8, 'bytes': 16}]}
            files, used = module.verify_frames(payload, directory, time.monotonic() + 2, [1024], 1024)
            self.assertEqual(used, 16)
            self.assertEqual(files[0]['sha256'], hashlib.sha256(pixels).hexdigest())
            (directory / 'frame-00.rgba').write_bytes(bytes([1, 2, 3, 0] * 4))
            with self.assertRaisesRegex(module.base.InventoryError, 'alpha'):
                module.verify_frames(payload, directory, time.monotonic() + 2, [1024], 1024)

    def test_retirement_census_failure_still_cleans_and_is_terminal(self):
        real_children = module.base._RUNNER.children
        calls = 0
        def census():
            nonlocal calls
            calls += 1
            if calls == 2:  # Initial refusal guard succeeds; post-exit census fails.
                raise OSError('injected proc census failure')
            return real_children()
        witness = {}
        with mock.patch.object(module.base._RUNNER, 'children', side_effect=census), \
                mock.patch.object(module.base._RUNNER, 'cleanup', wraps=module.base._RUNNER.cleanup) as cleanup, \
                mock.patch.object(module.base, 'tree_rss', return_value=(0, [])):
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(module.base.RetirementError, 'owned_retirement_unconfirmed'):
                    module.base.run_owned(['/bin/true'], empty, time.monotonic() + 2,
                                          witness=witness, require_clean_exit=True)
            cleanup.assert_called_once_with(0)
        self.assertIn('injected proc census failure', witness['retirement_census_error'])
        self.assertEqual(module.base.TERMINAL_REASON, 'owned_retirement_unconfirmed')
        self.assertEqual(real_children(), [])

    def test_actual_orphan_is_not_stop_pass_even_when_supervisor_can_reap(self):
        with tempfile.TemporaryDirectory() as temp:
            pids = Path(temp) / 'pid'
            script = ("import os,time; child=os.fork();"
                      f"open({str(pids)!r},'w').write(str(child)) if child else None;"
                      "os.close(1) if not child else None;os.close(2) if not child else None;"
                      "time.sleep(30) if not child else None")
            witness = {}
            with open('/dev/null', 'rb') as empty:
                with self.assertRaises(module.base.RetirementError):
                    module.base.run_owned(['/usr/bin/python3', '-I', '-c', script], empty,
                                          time.monotonic() + 3, witness=witness, require_clean_exit=True)
            self.assertTrue(witness['external_cleanup_needed'])
            self.assertFalse(Path('/proc/' + pids.read_text()).exists())
            self.assertIsNotNone(module.base.TERMINAL_REASON)

    def test_live_helper_adopted_allocating_grandchild_trips_rss_before_stop(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            helper_pid = root / 'helper'
            grand_pid = root / 'grandchild'
            adopted_ppid = root / 'adopted-ppid'
            # The intermediate exits, while the original helper stays alive.
            # The allocating grandchild is adopted by our exclusive subreaper;
            # a traversal rooted only at the still-live helper would miss it.
            script = f"""import os,time
launcher_pid = os.getppid()
open({str(helper_pid)!r},'w').write(str(os.getpid()))
intermediate = os.fork()
if intermediate == 0:
    grandchild = os.fork()
    if grandchild:
        os._exit(0)
    os.setsid()
    deadline = time.monotonic() + 2
    while os.getppid() != launcher_pid:
        if time.monotonic() >= deadline:
            os._exit(7)
        time.sleep(0.001)
    open({str(grand_pid)!r},'w').write(str(os.getpid()))
    open({str(adopted_ppid)!r},'w').write(str(os.getppid()))
    memory = bytearray(48 * 1024 * 1024)
    for index in range(0, len(memory), 4096):
        memory[index] = 1
    time.sleep(30)
else:
    os.waitpid(intermediate, 0)
    time.sleep(30)
"""
            witness = {}
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(module.base.RetirementError, 'owned_retirement_unconfirmed'):
                    module.base.run_owned(['/usr/bin/python3', '-I', '-c', script], empty,
                                          time.monotonic() + 4, witness=witness,
                                          rss_limit=32 * 1024**2, require_clean_exit=True)
            self.assertIn('sampled_tree_rss_limit', module.base.TERMINAL_REASON)
            self.assertGreater(witness['rss_peak_bytes'], 32 * 1024**2)
            self.assertTrue(grand_pid.exists(), 'actual allocating adopted process must have started')
            self.assertEqual(int(adopted_ppid.read_text()), os.getpid())
            self.assertIn(int(grand_pid.read_text()), witness['last_tree_pids'])
            self.assertIn(int(helper_pid.read_text()), witness['last_tree_pids'])
            for path in (helper_pid, grand_pid):
                self.assertFalse(Path('/proc/' + path.read_text()).exists(), 'all owned processes must be reaped')
            self.assertEqual(module.base._RUNNER.children(), [])

    def test_sampled_rss_guard_is_terminal_before_later_spawns(self):
        with mock.patch.object(module.base, 'tree_rss', return_value=(2048, [123])):
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(module.base.InventoryError, 'sampled_tree_rss_limit'):
                    module.base.run_owned(['/bin/sleep', '30'], empty, time.monotonic() + 2, rss_limit=1024)
        self.assertIsNotNone(module.base.TERMINAL_REASON)

    def test_runtime_tool_provenance_failure_preserves_all_43_not_run(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            raw = json.dumps({'entries': [{'case_id': f'{i:024x}', 'classification': 'video'} for i in range(43)]}).encode()
            inventory = root / 'inventory.json'
            inventory.write_bytes(raw)
            out = root / 'out'
            args = ['decode_inventory.py', '--inventory', str(inventory), '--inventory-sha256', hashlib.sha256(raw).hexdigest(),
                    '--decoder', str(root / 'missing-decoder'), '--expected-video-count', '43', '--output', str(out)]
            with mock.patch('sys.argv', args):
                self.assertEqual(module.main(), 2)
            receipt = json.loads((out / 'receipt.json').read_text())
            self.assertEqual(len(receipt['results']), 43)
            self.assertTrue(all(r['decode'] == 'not_run' for r in receipt['results']))
            self.assertFalse(receipt['complete'])

    def test_ffmpeg_version_failure_preserves_all43_receipts_without_decoder_spawn(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            raw = json.dumps({'entries': [{'case_id': f'{i:024x}', 'classification': 'video'} for i in range(43)]}).encode()
            inventory = root / 'inventory.json'
            inventory.write_bytes(raw)
            tool = root / 'mock-tool'
            tool.write_bytes(b'identity only, never executable')
            output = root / 'out'
            argv = ['decode_inventory.py', '--inventory', str(inventory), '--inventory-sha256', hashlib.sha256(raw).hexdigest(),
                    '--decoder', str(tool), '--expected-video-count', '43', '--output', str(output)]
            original_open = module.base.secure_open
            def open_tool(path):
                return original_open(tool if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
            versions = [(0, b'mocked ffprobe version', b''), (1, b'', b'mocked ffmpeg failure')]
            with mock.patch('sys.argv', argv), \
                    mock.patch.object(module.base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(module.base, 'run_owned', side_effect=versions) as external:
                self.assertEqual(module.main(), 2)
                self.assertEqual(external.call_count, 2, 'only mocked version calls; no decoder/media/GPU')
            receipt = json.loads((output / 'receipt.json').read_text())
            self.assertEqual(receipt['denominator'], 43)
            self.assertEqual(receipt['all_video_denominator'], 43)
            self.assertFalse(receipt['complete'])
            self.assertIn('tool_version_failed', receipt['tool_setup_error'])
            self.assertEqual(receipt['tool_integrity_error'], 'tool_setup_incomplete')
            self.assertEqual(len(receipt['results']), 43)
            for case in receipt['results']:
                self.assertEqual(case['decode'], 'not_run')
                self.assertEqual(json.loads((output / (case['case_id'] + '.json')).read_text()), case)

    def test_wrong_cor_and_partial_denominator_fail_before_decoder(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            case = {'case_id': 'a' * 24, 'entrypoint': 'clip', 'private_path': temp,
                    'content': {'files': [{'path': 'clip', 'status': 'HASHED', 'sha256': '0' * 64}]}}
            (root / 'clip').write_bytes(b'not the COR bytes')
            with mock.patch.object(module.base, 'run_owned') as spawn:
                result = module.decode_case(case, None, None, root / 'frames', time.monotonic() + 2, 16, 10, [4096], [4096])
                self.assertEqual(result['reason'], 'COR_hash_mismatch')
                spawn.assert_not_called()
            with self.assertRaises(module.base.InventoryError):
                module.base.select_cases({'entries': [{'case_id': f'{i:024x}', 'classification': 'video'} for i in range(42)]}, 43)


if __name__ == '__main__':
    unittest.main()
