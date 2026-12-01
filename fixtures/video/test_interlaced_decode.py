"""Independent literal-field oracle controls; no FFmpeg/media/device processes."""
import importlib.util
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('interlaced_decode', Path(__file__).with_name('interlaced_decode.py'))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def output_frame(value):
    return bytes([value, value, value, 255]) * 4096


def output_facts(order='tt', start=0):
    count = 8 if order == 'progressive' else 16 - start
    step = 40_000_000 if order == 'progressive' else 20_000_000
    return {'eof_observed': True, 'frames': [{'source_pts_ns': (i + start) * step, 'pts_ns': i * step,
        'duration_ns': step, 'width': 64, 'height': 64, 'stride': 256, 'bytes': 16384, 'opaque': True} for i in range(count)]}


class InterlaceOracleTests(unittest.TestCase):
    def setUp(self):
        module.base.CANCELLED = False
        module.base.TERMINAL_REASON = None

    def tearDown(self):
        module.base.CANCELLED = False
        module.base.TERMINAL_REASON = None

    def test_literal_weave_swaps_display_parity_without_changing_time_ramp(self):
        tff, bff = module.woven('tt'), module.woven('bb')
        self.assertEqual(len(tff), 8 * 64 * 64 * 3)
        self.assertEqual(tff[:64], bytes([32]) * 64)
        self.assertEqual(tff[64:128], bytes([40]) * 64)
        self.assertEqual(bff[:64], bytes([40]) * 64)
        self.assertEqual(bff[64:128], bytes([32]) * 64)
        self.assertEqual(tff[4096:12288], bytes([128]) * 8192)

    def test_fixed3_bound_rejects_wrong_parity_weave_and_retained_edge_corruption(self):
        for order in ('tt', 'bb'):
            checked = module.check_frame(output_frame(48), order, 2)
            self.assertEqual(checked['retained_pixels'], 32 * 64)
            self.assertEqual(checked['interpolated_pixels'], 24 * 48)
            for bad in (output_frame(56), bytes(channel for y in range(64) for _x in range(64)
                for channel in (*([48 if y % 2 == (0 if order == 'tt' else 1) else 56] * 3), 255))):
                with self.assertRaisesRegex(module.base.InventoryError, 'numeric_mismatch'):
                    module.check_frame(bad, order, 2)
            edge = bytearray(output_frame(48))
            edge_row = 0 if order == 'tt' else 1
            edge[edge_row * 256] += 8
            with self.assertRaisesRegex(module.base.InventoryError, 'numeric_mismatch'):
                module.check_frame(edge, order, 2)

    def test_exact_origin_rate_duration_end_and_odd_field_seek(self):
        module.check_timing(output_facts(), 'tt', 0)
        module.check_timing(output_facts('bb', 7), 'bb', 7)
        module.check_timing(output_facts('progressive'), 'progressive', 0)
        for defect in ('origin', 'duration', 'rate', 'eof', 'count'):
            facts = output_facts()
            if defect == 'origin':
                for frame in facts['frames']:
                    frame['source_pts_ns'] += 1
            elif defect == 'duration':
                facts['frames'][-1]['duration_ns'] += 1
            elif defect == 'rate':
                facts['frames'][1]['pts_ns'] = 40_000_000
            elif defect == 'eof':
                facts['eof_observed'] = False
            else:
                facts['frames'].pop()
            with self.subTest(defect=defect), self.assertRaises(module.base.InventoryError):
                module.check_timing(facts, 'tt', 0)

    def test_preflight_header_identity_and_decoded_parity_are_independent(self):
        for order, persisted, interlaced, top in [('tt', 'tb', 1, 1), ('bb', 'bt', 1, 0),
                                                    ('progressive', 'progressive', 0, 0)]:
            header = {'streams': [{'width': 64, 'height': 64, 'pix_fmt': 'yuv444p', 'field_order': persisted,
                'color_space': 'bt709', 'color_range': 'pc', 'color_transfer': 'iec61966-2-1',
                'color_primaries': 'bt709', 'r_frame_rate': '25/1', 'time_base': '1/1000'}]}
            frames = {'frames': [{'interlaced_frame': interlaced, 'top_field_first': top} for _ in range(8)]}
            def replies():
                return [(json.dumps(header).encode(), {}), (json.dumps(frames).encode(), {}), (b'literal', {})]
            with self.subTest(order=order), mock.patch.object(module.color, 'tool', side_effect=replies()) as tool:
                result = module.preflight(order, None, b'literal', time.monotonic() + 3)
                self.assertEqual(tool.call_count, 3)
                self.assertEqual(result['decoded_frame_flags'], frames['frames'])
                self.assertEqual(result['coarse_timebase_diagnostic']['status'], 'NOT_VERIFIED')
            for defect in ('wrong_parity', 'wrong_interlaced', 'seven', 'nine', 'bool'):
                bad = json.loads(json.dumps(frames))
                if defect == 'wrong_parity':
                    bad['frames'][4]['top_field_first'] = 1 - top
                elif defect == 'wrong_interlaced':
                    bad['frames'][4]['interlaced_frame'] = 1 - interlaced
                elif defect == 'seven':
                    bad['frames'].pop()
                elif defect == 'nine':
                    bad['frames'].append(bad['frames'][0])
                else:
                    bad['frames'][0]['interlaced_frame'] = bool(interlaced)
                with self.subTest(order=order, defect=defect), mock.patch.object(module.color, 'tool',
                        side_effect=[(json.dumps(header).encode(), {}), (json.dumps(bad).encode(), {})]) as tool, \
                        mock.patch.object(module, 'candidate') as candidate:
                    with self.assertRaises(module.base.InventoryError):
                        module.preflight(order, None, b'literal', time.monotonic() + 3)
                    self.assertEqual(tool.call_count, 2)
                    candidate.assert_not_called()
            # Correct decoded parity cannot rescue the wrong persisted summary.
            header['streams'][0]['field_order'] = 'tt' if order == 'tt' else 'bb'
            with mock.patch.object(module.color, 'tool', side_effect=replies()) as tool:
                with self.assertRaisesRegex(module.base.InventoryError, 'actual_interlace_header_not_authored'):
                    module.preflight(order, None, b'literal', time.monotonic() + 3)
                self.assertEqual(tool.call_count, 1)
        # Header+decoded flags pass but storage bytes still must match exactly.
        header['streams'][0]['field_order'] = 'progressive'
        with mock.patch.object(module.color, 'tool', side_effect=[(json.dumps(header).encode(), {}),
                (json.dumps(frames).encode(), {}), (b'changed literal', {})]):
            with self.assertRaisesRegex(module.base.InventoryError, 'literal_roundtrip_mismatch'):
                module.preflight('progressive', None, b'literal', time.monotonic() + 3)

    def test_wrong_decoded_flags_stop_main_before_any_helper_invocation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tool_path = root / 'tool'
            tool_path.write_bytes(b'identity only')
            fixture = root / 'fixture'
            fixture.write_bytes(b'literal')
            out = root / 'out'
            original_open = module.base.secure_open
            def open_tool(path):
                return original_open(tool_path if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
            header = {'streams': [{'width': 64, 'height': 64, 'pix_fmt': 'yuv444p', 'field_order': 'tb',
                'color_space': 'bt709', 'color_range': 'pc', 'color_transfer': 'iec61966-2-1',
                'color_primaries': 'bt709', 'r_frame_rate': '25/1', 'time_base': '1/1000'}]}
            wrong = {'frames': [{'interlaced_frame': 1, 'top_field_first': 0} for _ in range(8)]}
            with mock.patch('sys.argv', ['interlaced_decode.py', '--decoder', str(tool_path), '--output', str(out)]), \
                    mock.patch.object(module.base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(module.base, 'run_owned', return_value=(0, b'mock version', b'')) as run, \
                    mock.patch.object(module, 'generate', return_value=(fixture, b'literal', {})), \
                    mock.patch.object(module.color, 'tool', side_effect=[(json.dumps(header).encode(), {}),
                        (json.dumps(wrong).encode(), {})]), mock.patch.object(module, 'candidate') as candidate:
                self.assertEqual(module.main(), 2)
                candidate.assert_not_called()
                self.assertTrue(all(call.args[0][-1] == '-version' for call in run.call_args_list))
            receipt = json.loads((out / 'receipt.json').read_text())
            self.assertEqual([r['status'] for r in receipt['results']], ['FAILED', 'NOT_RUN', 'NOT_RUN'])
            self.assertIn('decoded_parity_not_authored', receipt['results'][0]['reason'])
            facts = json.loads(receipt['results'][0]['reason'].split(':', 1)[1])
            self.assertEqual(facts['failed_index'], 0)
            self.assertEqual(facts['count'], 8)
            self.assertEqual(facts['first9'][0]['top_field_first'], {'type': 'int', 'value': 0})
            self.assertEqual(facts['first9'][0]['interlaced_frame'], {'type': 'int', 'value': 1})
            self.assertFalse(receipt['complete'])

    def test_missing_decoder_persists_three_not_run_cases(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out = root / 'out'
            with mock.patch('sys.argv', ['interlaced_decode.py', '--decoder', str(root / 'missing'), '--output', str(out)]):
                self.assertEqual(module.main(), 2)
            receipt = json.loads((out / 'receipt.json').read_text())
            self.assertEqual(receipt['denominator'], 3)
            self.assertEqual(len(receipt['results']), 3)
            self.assertTrue(all(r['status'] == 'NOT_RUN' for r in receipt['results']))
            self.assertFalse(receipt['complete'])

    def test_first_failed_case_stops_later_cases_and_retains_receipt(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tool = root / 'tool'
            tool.write_bytes(b'identity only, not executable')
            out = root / 'out'
            original_open = module.base.secure_open
            def open_tool(path):
                return original_open(tool if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
            with mock.patch('sys.argv', ['interlaced_decode.py', '--decoder', str(tool), '--output', str(out), '--preflight-only']), \
                    mock.patch.object(module.base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(module.base, 'run_owned', return_value=(0, b'mock version', b'')), \
                    mock.patch.object(module, 'generate', side_effect=module.base.InventoryError('fixture failure')) as generate:
                self.assertEqual(module.main(), 2)
            generate.assert_called_once()
            receipt = json.loads((out / 'receipt.json').read_text())
            self.assertEqual([r['status'] for r in receipt['results']], ['FAILED', 'NOT_RUN', 'NOT_RUN'])
            self.assertFalse(receipt['complete'])
            self.assertIsNone(receipt['terminal_retirement_fault'])


    def test_interlaced10_literal_keeps_nonzero_lowbits_and_plane_layout(self):
        import struct
        for sub,frame_bytes in [('420',12288),('422',16384),('444',24576)]:
            with mock.patch.object(module,'DEPTH',10), mock.patch.object(module,'SUBSAMPLING',sub):
                tff=module.woven('tt'); bff=module.woven('bb')
                self.assertEqual(len(tff),frame_bytes*8)
                self.assertEqual(struct.unpack_from('<H',tff,0)[0],129)
                self.assertEqual(struct.unpack_from('<H',tff,128)[0],161)
                self.assertEqual(struct.unpack_from('<H',bff,0)[0],161)
                self.assertEqual(struct.unpack_from('<H',tff,8192)[0],512)

class Interlaced12Controls(unittest.TestCase):
    def test_high_depth_field_layout_and_parity(self):
        import struct
        for sub,size in [('420',12288),('422',16384),('444',24576)]:
            with mock.patch.object(module,'DEPTH',12), mock.patch.object(module,'SUBSAMPLING',sub):
                top=module.woven('tt'); bottom=module.woven('bb')
                self.assertEqual(len(top),size*8)
                self.assertEqual(struct.unpack_from('<H',top,0)[0],513)
                self.assertEqual(struct.unpack_from('<H',top,128)[0],641)
                self.assertEqual(struct.unpack_from('<H',bottom,0)[0],641)
                self.assertEqual(struct.unpack_from('<H',top,8192)[0],2048)


if __name__ == '__main__':
    unittest.main()
