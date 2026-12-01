"""Pure pre-run numeric controls: expected values never come from decoder output."""
import importlib.util
from pathlib import Path
import unittest

_SPEC = importlib.util.spec_from_file_location('color_contract', Path(__file__).with_name('color_contract.py'))
oracle = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(oracle)


class NumericContractTests(unittest.TestCase):
    def test_locked_predeclared_values_and_anchors(self):
        for (matrix, full), expected in oracle.LOCKED_MATRIX.items():
            self.assertEqual(oracle.expected_rgb(oracle.YUV_PATCH, matrix, full), expected)
        for (matrix, full), expected in oracle.LOCKED_DEFAULTS.items():
            self.assertEqual(oracle.expected_rgb(oracle.YUV_PATCH, matrix, full, matrix, matrix), expected)
        self.assertEqual(oracle.expected_rgb(oracle.PRIMARY_PATCH, 'smpte170m', False, 'smpte170m', 'smpte170m'), (231, 70, 51))
        self.assertEqual(oracle.expected_rgb((126, 128, 128), 'bt709', False, 'bt709'), (140, 140, 140))
        for matrix in ('bt709', 'smpte170m'):
            self.assertEqual(oracle.expected_rgb((16, 128, 128), matrix, False), (0, 0, 0))
            self.assertEqual(oracle.expected_rgb((235, 128, 128), matrix, False), (255, 255, 255))

    def test_wrong_matrix_range_transfer_primaries_controls_are_discriminating(self):
        def delta(a, b):
            return max(abs(x - y) for x, y in zip(a, b))
        self.assertGreaterEqual(delta(oracle.LOCKED_MATRIX['smpte170m', False], oracle.LOCKED_MATRIX['bt709', False]), 8)
        self.assertGreaterEqual(delta(oracle.LOCKED_MATRIX['smpte170m', False], oracle.LOCKED_MATRIX['smpte170m', True]), 8)
        correct = oracle.expected_rgb(oracle.YUV_PATCH, 'bt709', False, 'bt709', 'bt709')
        wrong_transfer = oracle.expected_rgb(oracle.YUV_PATCH, 'bt709', False, 'iec61966-2-1', 'bt709')
        self.assertGreaterEqual(delta(correct, wrong_transfer), 8)
        correct = oracle.expected_rgb(oracle.PRIMARY_PATCH, 'smpte170m', False, 'smpte170m', 'smpte170m')
        wrong_primaries = oracle.expected_rgb(oracle.PRIMARY_PATCH, 'smpte170m', False, 'smpte170m', 'bt709')
        self.assertGreaterEqual(delta(correct, wrong_primaries), 8)


if __name__ == '__main__':
    unittest.main()
