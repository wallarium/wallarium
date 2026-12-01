"""Pure concat/source-identity controls; no helper launch or audio device."""
import struct
import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import audio_concat_probe as probe


class AudioConcatTests(unittest.TestCase):
    def test_distinct_source_origins_and_cut_preserve_exact_pcm_order(self):
        a = b"".join(struct.pack("<hh", n, -n) for n in [10, 11, 12])
        b = b"".join(struct.pack("<hh", n, -n) for n in [100, 101])
        for cut in range(11):
            actual = list(struct.iter_unpack("<hh", probe.concatenate(a, b, 10, cut, 1, 1)))
            expected = [(a_value, -a_value) for a_value in [11, 12, 10, 11, 12, 10, 11, 12, 10, 11][:cut]]
            expected += [(100 + (1 + n) % 2, -(100 + (1 + n) % 2)) for n in range(10 - cut)]
            self.assertEqual(actual, expected)
        self.assertNotEqual(probe.concatenate(a, b, 10, 5), probe.concatenate(a, b, 10, None), "continuing A forever cannot pass distinct-source control")

    def test_full_cut_capture_grid_is_declared_and_never_only_aligned_cases(self):
        cases = list(probe.cases())
        self.assertEqual(len(cases), 2049)
        pairs = {(case["cut"], case["capture_offset"]) for case in cases[1:]}
        self.assertEqual(len(pairs), 2048)
        self.assertEqual({(cut - offset) % probe.WINDOW for cut, offset in pairs}, set(range(probe.WINDOW)))
        self.assertTrue(any(cut % 64 == 32 for cut, _ in pairs), "unaligned actual B origin0 must be tested")

    def test_invalid_pcm_and_bounds_refuse(self):
        for pcm, origin, frames in [(b"", 0, 1), (b"bad", 0, 1), (b"0000", -1, 1), (b"0000", 0, -1)]:
            with self.assertRaises(ValueError):
                probe.source_span(pcm, origin, frames)
        with self.assertRaises(ValueError):
            probe.concatenate(b"0000", b"1111", 10, 11)


if __name__ == "__main__":
    unittest.main()
