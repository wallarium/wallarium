#!/usr/bin/python3
"""Pure CPU oracle tests. Imports no native driver, compositor or process helper."""
import importlib.util
from pathlib import Path
import unittest

SPEC = importlib.util.spec_from_file_location("pointer_ledger_model", Path(__file__).with_name("ledger_model.py"))
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)


def literal(words, size=(384, 384)):
    width, height = size
    pixels = bytearray(model.BACKGROUND * (width * height))
    for bit in range(3072):
        value = (words[bit // 16] if bit // 16 < len(words) else 0) >> (15 - bit % 16) & 1
        row = bytes([value * 255] * 3 + [255]) * 4
        for y in range(bit // 64 * 4, bit // 64 * 4 + 4):
            at = (y * width + bit % 64 * 4) * 4
            pixels[at:at + 16] = row
    return pixels


class OracleTests(unittest.TestCase):
    def test_full_literal_and_truncation_or_nonliteral_cell_fail(self):
        data = literal([0x5054, 1, 0, 0, 384, 384, 120, 0])
        self.assertEqual(model.decode(data, (384, 384))["events"], [])
        with self.assertRaises(ValueError): model.decode(data[:-4], (384, 384))
        data[4 * 384 + 4] = 127
        with self.assertRaises(ValueError): model.decode(data, (384, 384))

    def test_untrusted_and_fault_or_unused_words_fail(self):
        for words in ([0, 1, 0, 0, 384, 384, 120, 0],
                      [0x5054, 1, 0, 0, 384, 384, 120, 0, 1],
                      [0x5054, 1, 1, 1, 384, 384, 120, 0, 1, 0, 0, 32, 48, 32, 48, 32, 48, 1, 0]):
            with self.assertRaises(ValueError): model.decode(literal(words), (384, 384))

    def test_background_all_pixels_not_just_samples(self):
        data = literal([0x5054, 1, 0, 0, 384, 384, 120, 0])
        data[-1] = 0
        with self.assertRaises(ValueError): model.decode(data, (384, 384))

    def test_click_exact_order_buttons_and_coordinates(self):
        before = {"total": 0, "events": [], "size": [384, 384]}
        rows = [[kind, 1, 1, 32, 48, 32, 48, 16, 16, 1, buttons]
                for kind, buttons in ((1, 0), (2, 1), (3, 0), (4, 0))]
        after = {"total": 4, "events": rows, "size": [384, 384]}
        self.assertEqual(model.click(before, after), rows)
        for index, replacement in ((2, 0), (3, 33), (7, 32), (10, 0)):
            changed = [row[:] for row in rows]
            changed[1][index] = replacement
            with self.assertRaises(ValueError): model.click(before, dict(after, events=changed))
        with self.assertRaises(ValueError): model.click(before, dict(after, events=rows[1:]))
        with self.assertRaises(ValueError): model.click(before, dict(after, events=rows + [[5, 0, 1, 32, 48, 32, 48, 32, 48, 1, 0]], total=5))
        with self.assertRaises(ValueError): model.no_click_edges(before, after)

    def test_occlusion_hover_must_have_exact_known_point_and_shape(self):
        before = {"total": 0, "events": [], "size": [384, 384]}
        leave = [5, 0, 1, 32, 48, 32, 48, 32, 48, 1, 0]
        enter = [1, 1, 1, 32, 48, 32, 48, 16, 16, 1, 0]
        self.assertEqual(model.no_click_edges(before, dict(before, total=2, events=[leave, enter])), [leave, enter])
        changed = leave[:]; changed[3] = 999
        with self.assertRaises(ValueError): model.no_click_edges(before, dict(before, total=1, events=[changed]))
        with self.assertRaises(ValueError): model.no_click_edges(before, dict(before, total=2, events=[enter, leave]))

    def test_suffix_cannot_change_or_truncate_previous_records(self):
        row = [1, 0, 1, 352, 272, 352, 272, 352, 272, 1, 0]
        before = {"total": 1, "events": [row], "size": [384, 384]}
        with self.assertRaises(ValueError): model.suffix(before, dict(before, events=[]))
        changed = row[:]; changed[3] = 351
        with self.assertRaises(ValueError): model.suffix(before, dict(before, events=[changed]))

    def test_actual_owner_geometry_scale_and_nonfinite_controls(self):
        output = {"logical": {"scale": 1.0, "x": 0, "y": 0, "width": 800, "height": 600}}
        window = {"pid": 123, "layout": {"tile_pos_in_workspace_view": [0.0, 0.0],
                   "window_offset_in_tile": [0.0, 0.0], "window_size": [800.0, 600.0]}}
        self.assertEqual(model.content_geometry(window, output, 123), (800, 600))
        with self.assertRaises(ValueError): model.content_geometry(window, output, 124)
        output["logical"]["scale"] = 1.25
        with self.assertRaises(ValueError): model.content_geometry(window, output, 123)
        output["logical"]["scale"] = 1.0
        window["layout"]["window_size"] = [float("nan"), 600]
        with self.assertRaises(ValueError): model.content_geometry(window, output, 123)
        window["layout"]["window_size"] = [800, 600]
        window["layout"]["window_offset_in_tile"] = [1, 0]
        with self.assertRaises(ValueError): model.content_geometry(window, output, 123)


if __name__ == "__main__":
    unittest.main()
