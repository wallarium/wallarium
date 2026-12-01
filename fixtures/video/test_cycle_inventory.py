"""Bounded actual-cycle evidence parser controls, no external assets/decoder."""
import importlib.util
import hashlib
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest import mock

_SPEC = importlib.util.spec_from_file_location('cycle_decode', Path(__file__).with_name('decode_inventory.py'))
module = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(module)


class CycleTests(unittest.TestCase):
    def test_exact_cycle_facts_and_saved_pixels_then_wrong_second_end_fail(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            loops = []
            record = {'index': 0, 'source_pts_ns': -300000000, 'pts_ns': 0, 'duration_ns': 50000000,
                      'width': 1, 'height': 1, 'stride': 4, 'bytes': 4, 'opaque': True,
                      'file': 'frame-00.rgba'}
            for index in range(2):
                name = f'loop-{index}'
                (root / name).mkdir()
                (root / name / 'frame-00.rgba').write_bytes(bytes([1, 2, 3, 255]))
                (root / f'{name}.frames.jsonl').write_text(json.dumps(record) + '\n')
                loops.append({'directory': name, 'facts_file': f'{name}.frames.jsonl', 'frame_count': 1,
                              'cycle_duration_ns': 50000000, 'actual_eof': True,
                              'children_before_restart': [], 'frames': [record.copy()]})
            payload = {'loops': loops}
            oracle = {'facts': {'streams': [{'time_base': '1/1000'}],
                                'packets': [{'pts': -300, 'duration': 50}]}}
            verified, used = module.verify_cycles(payload, root, time.monotonic() + 3, [8192], 8192, oracle, 2048)
            self.assertEqual(verified['status'], 'matched')
            self.assertGreater(used, 8)
            loops[1]['cycle_duration_ns'] += 1
            with self.assertRaisesRegex(module.base.InventoryError, 'cycle_end'):
                module.verify_cycles(payload, root, time.monotonic() + 3, [8192], 8192, oracle, 2048)

    def test_pre_restart_census_failure_latches_despite_successful_final_stop(self):
        for missing in (False, True):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temp:
                module.base.TERMINAL_REASON = None
                module.base.CANCELLED = False
                root = Path(temp)
                media = root / 'clip'
                media.write_bytes(b'original bytes')
                case = {'case_id': 'a' * 24, 'entrypoint': 'clip', 'private_path': temp,
                        'content': {'files': [{'path': 'clip', 'status': 'HASHED',
                                              'sha256': hashlib.sha256(media.read_bytes()).hexdigest()}]}}
                loop = {'directory': 'loop-0', 'facts_file': 'loop-0.frames.jsonl', 'actual_eof': True}
                if not missing:
                    loop['children_before_restart'] = [123]
                def owned(argv, stdin, deadline, pass_fds=(), **kwargs):
                    if '-show_packets' in argv:
                        return 0, json.dumps({'streams': [{'time_base': '1/1000'}],
                                              'packets': [{'pts': 0, 'duration': 50}]}).encode(), b''
                    return 0, json.dumps({'decode': 'ok', 'error': None, 'loops': [loop, {}],
                                         'stop': {'status': 'joined_child_empty', 'children_after': []}}).encode(), b''
                with mock.patch.object(module.base, 'run_owned', side_effect=owned) as runner:
                    failed = module.decode_case(case, 123, 456, root / 'frames', time.monotonic() + 3,
                                                2048, 60, [8192], [8192], actual_cycles=True)
                    self.assertEqual(failed['reason'], 'actual_cycle_pre_restart_retirement_unconfirmed')
                    self.assertEqual(module.base.TERMINAL_REASON, failed['reason'])
                    later = module.decode_case(case, 123, 456, root / 'later', time.monotonic() + 3,
                                               2048, 60, [8192], [8192], actual_cycles=True)
                    self.assertEqual(later['decode'], 'not_run')
                    self.assertEqual(runner.call_count, 2)
        module.base.TERMINAL_REASON = None

    def test_jsonl_byte_line_count_are_bounded_before_json_parse(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / 'loop-0').mkdir()
            path = root / 'loop-0.frames.jsonl'
            payload = {'loops': [{'directory': 'loop-0', 'facts_file': path.name,
                                  'actual_eof': True, 'children_before_restart': []}, {}]}
            path.write_bytes(b' ' * 1025 + b'\n')
            with self.assertRaisesRegex(module.base.InventoryError, 'line_or_count'):
                module.verify_cycles(payload, root, time.monotonic() + 3, [4096], 4096, {}, 2048)
            with path.open('wb') as stream:
                stream.truncate(2048 * 1024 + 1)
            with self.assertRaisesRegex(module.base.InventoryError, 'fact_bytes'):
                module.verify_cycles(payload, root, time.monotonic() + 3, [4096], 4096, {}, 2048)


if __name__ == '__main__':
    unittest.main()
