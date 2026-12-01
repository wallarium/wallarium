"""Actual-byte numeric/geometry oracle controls without candidate or FFmpeg."""
import importlib.util
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest import mock

_SPEC = importlib.util.spec_from_file_location('color_inventory', Path(__file__).with_name('color_inventory.py'))
module = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(module)


class ColorInventoryTests(unittest.TestCase):
    def test_literal_corner_permutation_and_wrong_rotation_fail_real_bytes(self):
        case = next(case for case in module.cases() if case['id'] == 'geometry-90-sar2')
        # Authored CCW90 permutation: green/yellow over red/blue. Explicitly
        # construct32x128 output, not by candidate geometry/filter expressions.
        width, height = 32, 128
        expected = ((0, 255, 0), (255, 255, 0), (255, 0, 0), (0, 0, 255))
        pixels = bytes(channel for y in range(height) for x in range(width)
                       for channel in (*expected[(2 if y >= 64 else 0) + (1 if x >= 16 else 0)], 255))
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'frame.rgba'
            path.write_bytes(pixels)
            measured = module.check_pixels(case, path, time.monotonic() + 3)
            self.assertEqual(measured['max_channel_error'], 0)
            path.write_bytes(bytes([255, 0, 0, 255]) * (width * height))
            with self.assertRaisesRegex(module.base.InventoryError, 'numeric_pixel_mismatch'):
                module.check_pixels(case, path, time.monotonic() + 3)

    def test_wrong_SAR_rotation_order_is_not_hidden_by_same_pixel_count(self):
        case = next(case for case in module.cases() if case['id'] == 'sd576-default-sar3of2-rotate90')
        _, width, height = module.expected_pixel(case, 0, 0)
        self.assertEqual((width, height), (576, 960))
        # Wrong order yields864x640, same pixel count. Check literal band
        # positions so the oracle does not rely on byte length alone.
        top, _, _ = module.expected_pixel(case, 10, 10)
        bottom, _, _ = module.expected_pixel(case, 10, 950)
        self.assertEqual(top, case['expected'][3])
        self.assertEqual(bottom, (217, 116, 54))
        self.assertGreaterEqual(max(abs(a-b) for a,b in zip(bottom, (231,121,51))), 8)

    def test_untagged_RGB_and_all_missing_field_assumptions_are_actual(self):
        case = next(case for case in module.cases() if case['id'] == 'rgb-untagged')
        facts = {'width': 64, 'height': 16, 'pix_fmt': 'bgr0'}
        module.validate_header(case, facts)
        expected = ['untagged RGB matrix assumed identity', 'untagged RGB range assumed full',
                    'untagged RGB transfer assumed sRGB', 'untagged RGB primaries assumed BT.709/sRGB']
        self.assertEqual(len(module.check_assumptions(case, facts, expected)['actual_missing_fields']), 4)
        with self.assertRaisesRegex(module.base.InventoryError, 'assumptions_mismatch'):
            module.check_assumptions(case, facts, expected[:-1])
        facts['color_transfer'] = 'iec61966-2-1'
        with self.assertRaisesRegex(module.base.InventoryError, 'RGB_missing_tags'):
            module.validate_header(case, facts)

    def test_wrong_same_byte_count_output_shape_fails_actual_case_driver(self):
        case = next(case for case in module.cases() if case['id'] == 'sd576-default-sar3of2-rotate90')
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            encoded = root / 'encoded.mov'
            encoded.write_bytes(b'controlled encoded fixture')
            literal = b'literal source planes'
            facts = {'width': 640, 'height': 576, 'pix_fmt': 'yuv444p', 'sample_aspect_ratio': '3:2',
                     'color_range': 'tv', 'side_data_list': [{'side_data_type': 'Display Matrix', 'rotation': 90,
                         'displaymatrix': '\n00000000: 0 -65536 0\n00000001: 65536 0 0\n00000002: 0 0 1073741824\n'}]}
            wrong = {'decode': 'ok', 'prefix': {'frames': [{'width': 864, 'height': 640, 'stride': 3456,
                                                         'bytes': 576 * 960 * 4}]}}
            module.base.TERMINAL_REASON = None
            with mock.patch.object(module, 'generate', return_value=(encoded, literal, {})), \
                    mock.patch.object(module, 'header', return_value=(facts, {})), \
                    mock.patch.object(module, 'tool', return_value=(literal, {})), \
                    mock.patch.object(module.decode, 'decode_case', return_value=wrong), \
                    mock.patch.object(module, 'check_pixels') as pixels:
                result = module.run_case(case, None, None, root / 'case', time.monotonic() + 3, [4096], [4096])
                self.assertEqual(result['status'], 'FAILED')
                self.assertEqual(result['reason'], 'numeric_output_shape_not_predeclared_geometry')
                pixels.assert_not_called()

    def test_missing_decoder_preserves_fixed22_not_run_receipt(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            out = root / 'out'
            module.base.TERMINAL_REASON = None
            try:
                with mock.patch('sys.argv', ['color_inventory.py', '--decoder', str(root / 'missing'), '--output', str(out)]):
                    self.assertEqual(module.main(), 2)
                report = json.loads((out / 'receipt.json').read_text())
                self.assertEqual(report['denominator'], 22)
                self.assertEqual(len(report['results']), 22)
                self.assertTrue(all(item['status'] == 'NOT_RUN' for item in report['results']))
                self.assertFalse(report['complete'])
            finally:
                module.base.TERMINAL_REASON = None

    def test_stored_RGB_YUV_substitution_is_rejected_before_roundtrip_conversion(self):
        rgb = next(case for case in module.cases() if case['id'] == 'rgb-untagged')
        yuv = next(case for case in module.cases() if case['id'] == 'default-576-limited-untagged')
        geometry = next(case for case in module.cases() if case['id'] == 'geometry-0-sar1')
        for case, bad_format in ((rgb, 'yuv444p'), (yuv, 'rgb24'), (geometry, 'bgr0')):
            facts = {'width': case['width'], 'height': case['height'], 'pix_fmt': bad_format}
            with self.subTest(case=case['id']), self.assertRaisesRegex(module.base.InventoryError, 'stored_pixel_format'):
                module.validate_header(case, facts)

    def test_full_range_tagged_twin_cannot_claim_missing_range_coverage(self):
        case = next(case for case in module.cases() if case['id'] == 'default-576-full-untagged')
        facts = {'width': 64, 'height': 576, 'pix_fmt': 'yuvj444p', 'color_range': 'pc'}
        constraint = module.validate_header(case, facts)
        self.assertTrue(constraint.startswith('NOT_VERIFIED:'))
        facts['color_space'] = 'smpte170m'
        with self.assertRaisesRegex(module.base.InventoryError, 'missing_color_tags'):
            module.validate_header(case, facts)


    def test_generation_labels_frames_and_copies_input_display_matrix(self):
        case = next(case for case in module.cases() if case['id'] == 'geometry-90-sar2')
        commands = []
        def controlled_tool(argv, fd, deadline, **kwargs):
            commands.append(argv)
            Path(argv[-1]).write_bytes(b'controlled fixture')
            return b'', {}
        with tempfile.TemporaryDirectory() as directory:
            with mock.patch.object(module, 'tool', side_effect=controlled_tool):
                module.generate(case, Path(directory), time.monotonic() + 3)
        self.assertEqual(len(commands), 2)
        filters = commands[0][commands[0].index('-vf') + 1]
        self.assertEqual(commands[0][commands[0].index('-c:v') + 1], 'libx264rgb')
        self.assertEqual(commands[0][commands[0].index('-qp') + 1], '0')
        self.assertIn('setsar=2/1', filters)
        self.assertIn('setparams=range=pc:colorspace=gbr:color_trc=iec61966-2-1:color_primaries=bt709', filters)
        copy = commands[1]
        self.assertLess(copy.index('-display_rotation:v:0'), copy.index('-i'))
        self.assertEqual(copy[copy.index('-display_rotation:v:0') + 1], '90')
        self.assertEqual(copy[copy.index('-c') + 1], 'copy')
        self.assertNotIn('-metadata:s:v:0', copy)

    def test_geometry_codec_change_still_requires_actual_full_range_and_planar_RGB(self):
        case = next(case for case in module.cases() if case['id'] == 'geometry-0-sar1')
        facts = {'width': 64, 'height': 32, 'pix_fmt': 'gbrp', 'color_space': 'gbr',
                 'color_range': 'pc', 'color_transfer': 'iec61966-2-1', 'color_primaries': 'bt709'}
        module.validate_header(case, facts)
        del facts['color_range']
        with self.assertRaisesRegex(module.base.InventoryError, 'explicit_color_tags_not_preserved'):
            module.validate_header(case, facts)
        facts['color_range'] = 'pc'
        facts['pix_fmt'] = 'rgb24'
        with self.assertRaisesRegex(module.base.InventoryError, 'stored_pixel_format_not_preserved'):
            module.validate_header(case, facts)

    def test_fixture_preflight_checks_real_literal_bytes_without_candidate(self):
        case = next(case for case in module.cases() if case['id'] == 'rgb-tagged')
        facts = {'width': 64, 'height': 16, 'pix_fmt': 'bgr0', 'color_space': 'gbr',
                 'color_range': 'pc', 'color_transfer': 'iec61966-2-1', 'color_primaries': 'bt709'}
        module.base.TERMINAL_REASON = None
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            encoded = root / 'fixture.mkv'
            encoded.write_bytes(b'controlled fixture')
            literal = b'literal samples'
            with mock.patch.object(module, 'generate', return_value=(encoded, literal, {})), \
                    mock.patch.object(module, 'header', return_value=(facts, {})), \
                    mock.patch.object(module, 'tool', return_value=(literal, {})), \
                    mock.patch.object(module.decode, 'decode_case') as decode:
                result = module.run_case(case, None, None, root / 'case', time.monotonic() + 3,
                                         [4096], [4096], metadata_only=True)
                self.assertEqual(result['status'], 'VERIFIED')
                self.assertIn('NO_CANDIDATE_DECODE', result['scope'])
                decode.assert_not_called()
            with mock.patch.object(module, 'generate', return_value=(encoded, literal, {})), \
                    mock.patch.object(module, 'header', return_value=(facts, {})), \
                    mock.patch.object(module, 'tool', return_value=(b'wrong samples', {})), \
                    mock.patch.object(module.decode, 'decode_case') as decode:
                result = module.run_case(case, None, None, root / 'bad-case', time.monotonic() + 3,
                                         [4096], [4096], metadata_only=True)
                self.assertEqual(result['status'], 'FAILED')
                self.assertEqual(result['reason'], 'lossless_literal_planes_not_preserved')
                decode.assert_not_called()


if __name__ == '__main__':
    unittest.main()
