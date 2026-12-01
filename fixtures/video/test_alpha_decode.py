"""Pure controls for alpha decoding. Codec execution requires a separate run."""
import copy
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import alpha_decode as alpha


def payload(directory):
    stages = []
    for stage in range(3):
        records = []
        for i in range(1 if stage == 2 else 2):
            source = 1 if stage == 2 else i
            name = f'stage-{stage}-frame-{i}.rgba'
            (directory / name).write_bytes(alpha.literal_frame(source))
            records.append({'file': name, 'alpha': 'Straight', 'source_pts_ns': source * 100_000_000,
                            'pts_ns': i * 100_000_000, 'duration_ns': 100_000_000,
                            'width': 8, 'height': 4, 'stride': 32, 'bytes': 128})
        stages.append({'stage': stage, 'frames': records, 'eof': True,
                       'cycle_duration_ns': len(records) * 100_000_000, 'children_after_eof': []})
    return {'decode': 'ok', 'error': None, 'info': {'alpha': 'Straight', 'width': 8, 'height': 4},
            'stages': stages, 'stop': {'status': 'joined_child_empty', 'children_after': []}}


class AlphaTests(unittest.TestCase):
    def test_literal_transparent_rgb_and_matte_distinguish_bad_associations(self):
        raw = alpha.literal_frame(0)
        self.assertEqual(raw[:16], bytes((240, 32, 16, 0, 64, 192, 32, 64,
                                        32, 64, 224, 128, 16, 128, 240, 255)))
        self.assertNotEqual(raw, alpha.literal_frame(1))
        # Predeclared exact black/colored clear references; round once at final
        # integer composition. These test the oracle, not a GPU implementation.
        self.assertEqual([alpha.matte(p, (0, 0, 0)) for p in alpha.PIXELS],
                         [(0, 0, 0), (16, 48, 8), (16, 32, 112), (16, 128, 240)])
        clear = (32, 64, 96)
        self.assertEqual([alpha.matte(p, clear) for p in alpha.PIXELS],
                         [(32, 64, 96), (40, 96, 80), (32, 64, 160), (16, 128, 240)])
        pixel = alpha.PIXELS[2]
        once = alpha.matte(pixel, (0, 0, 0))
        twice = alpha.matte((*once, pixel[3]), (0, 0, 0))
        self.assertGreaterEqual(max(abs(a - b) for a, b in zip(once, twice)), 8)
        self.assertGreaterEqual(max(abs(a - b) for a, b in zip(once, pixel[:3])), 8)

    def test_actual_header_codec_format_and_marker_are_strict(self):
        valid = {'streams': [{'width': 8, 'height': 4, 'codec_name': 'ffv1', 'pix_fmt': 'bgra'}]}
        self.assertEqual(alpha.validate_header('ffv1', valid), valid['streams'][0])
        for key, value in [('pix_fmt', 'bgr0'), ('codec_name', 'h264'), ('width', 4)]:
            wrong = copy.deepcopy(valid)
            wrong['streams'][0][key] = value
            with self.assertRaises(alpha.base.InventoryError):
                alpha.validate_header('ffv1', wrong)
        wrong = copy.deepcopy(valid)
        wrong['streams'][0]['tags'] = {'ALPHA_MODE': '0'}
        with self.assertRaises(alpha.base.InventoryError):
            alpha.validate_header('ffv1', wrong)

    def test_full_real_files_exact_rgba_eof_restart_and_seek_are_checked(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            proof = payload(directory)
            self.assertEqual(len(alpha.verify(proof, directory)), 5)
            for path in directory.iterdir():
                original = path.read_bytes()
                corrupt = bytearray(original)
                corrupt[-1] ^= 1
                path.write_bytes(corrupt)
                with self.assertRaisesRegex(alpha.base.InventoryError, 'literal_rgba'):
                    alpha.verify(proof, directory)
                path.write_bytes(original)
            for key, value in [('alpha', 'Opaque'), ('source_pts_ns', 1), ('pts_ns', 1), ('duration_ns', 1)]:
                wrong = copy.deepcopy(proof)
                wrong['stages'][0]['frames'][0][key] = value
                with self.assertRaises(alpha.base.InventoryError):
                    alpha.verify(wrong, directory)
            wrong = copy.deepcopy(proof)
            wrong['stages'][2]['frames'] = []
            with self.assertRaisesRegex(alpha.base.InventoryError, 'exact_count'):
                alpha.verify(wrong, directory)
            wrong = copy.deepcopy(proof)
            wrong['stop']['children_after'] = [123]
            with self.assertRaises(alpha.base.RetirementError):
                alpha.verify(wrong, directory)
            wrong = copy.deepcopy(proof)
            del wrong['error']
            with self.assertRaises(alpha.base.InventoryError):
                alpha.verify(wrong, directory)

    def test_candidate_uses_retained_input_and_distinct_fixture_mode(self):
        with tempfile.TemporaryDirectory() as temp:
            parent = Path(temp)
            source = parent / 'input'
            source.write_bytes(b'retained')
            fd = alpha.base.secure_open(source)
            seen = []
            def owned(argv, retained, deadline, pass_fds, **kwargs):
                self.assertEqual(retained, fd)
                self.assertEqual(argv[-1], 'alpha-fixture')
                self.assertEqual(argv[2:5], ['2', '8000', '640'])
                self.assertTrue(kwargs['require_clean_exit'])
                seen.append(argv)
                return 0, json.dumps(payload(Path(argv[1]))).encode(), b''
            try:
                with mock.patch.object(alpha.base, 'run_owned', side_effect=owned):
                    result = alpha.candidate(fd, 99, parent / 'decoded', float('inf'))
                self.assertEqual(len(seen), 1)
                self.assertEqual(len(result['artifacts']), 5)
            finally:
                alpha.os.close(fd)

    def test_main_missing_helper_preserves_both_not_run_without_native(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / 'report'
            with mock.patch('sys.argv', ['alpha_decode', '--decoder', '/missing/alpha-helper', '--output', str(output)]), \
                 mock.patch.object(alpha.base, 'run_owned', side_effect=AssertionError('must not spawn')), \
                 mock.patch.object(alpha.signal, 'signal'):
                self.assertEqual(alpha.main(), 2)
            receipt = json.loads((output / 'receipt.json').read_text())
            self.assertEqual(receipt['denominator'], 2)
            self.assertFalse(receipt['complete'])
            self.assertEqual([r['status'] for r in receipt['results']], ['NOT_RUN', 'NOT_RUN'])


if __name__ == '__main__':
    unittest.main()
