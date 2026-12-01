"""Pure profile controls. No media, subprocess, GPU, or imports of candidate Rust."""
import copy
import unittest
import nv12_untagged as fixture


class UntaggedProfileControls(unittest.TestCase):
    def test_header_requires_untagged_hd_and_explicit_geometry(self):
        raw = dict(codec_name='h264', pix_fmt='yuv420p', width=64, height=578,
                   field_order='progressive', sample_aspect_ratio='1:1', chroma_location='left')
        fixture.validate_header(raw)
        for key, value in [('color_space', 'bt709'), ('color_transfer', 'bt709'),
                           ('color_primaries', 'bt709'), ('color_range', 'tv'),
                           ('sample_aspect_ratio', None), ('chroma_location', None),
                           ('field_order', 'unknown'), ('height', 576)]:
            broken = copy.deepcopy(raw)
            broken[key] = value
            with self.assertRaises(ValueError):
                fixture.validate_header(broken)
        argv = fixture.generation_argv('/pinned/ffmpeg', 'literal.yuv', 'fixture.mkv')
        self.assertNotIn('-colorspace', argv)
        self.assertNotIn('-color_trc', argv)
        self.assertIn('left', argv)

        # Separate mixed-tv branch; original four-missing checks above are retained.
        raw = dict(codec_name='h264', pix_fmt='yuv420p', width=64, height=578,
                   field_order='progressive', sample_aspect_ratio='1:1',
                   chroma_location='left', color_range='tv')
        before = copy.deepcopy(raw)
        fixture.validate_mixed_tv_header(raw)
        self.assertEqual(raw, before)
        with self.assertRaises(ValueError):
            fixture.validate_header(raw)  # Original four-missing contract stays strict.
        for key, value in [('color_range', None), ('color_range', 'unknown'),
                           ('color_range', 'pc'), ('color_range', False),
                           ('color_space', 'bt709'), ('color_transfer', 'bt709'),
                           ('color_primaries', 'bt709'), ('color_space', 709),
                           ('color_transfer', {}), ('color_primaries', []),
                           ('sample_aspect_ratio', None), ('chroma_location', 'center'),
                           ('field_order', 'unknown'), ('height', 576),
                           ('side_data_list', [{'rotation': 180}]),
                           ('tags', {'rotate': '90'})]:
            broken = copy.deepcopy(raw)
            broken[key] = value
            unchanged = copy.deepcopy(broken)
            with self.assertRaises(ValueError):
                fixture.validate_mixed_tv_header(broken)
            self.assertEqual(broken, unchanged)
        for missing in (None, 'unknown'):
            observed = copy.deepcopy(raw)
            observed.update(color_space=missing, color_transfer=missing,
                            color_primaries=missing)
            fixture.validate_mixed_tv_header(observed)

    def test_literal_full_planes_and_independent_all_pixel_oracle(self):
        raw = fixture.literal_frame(0) + fixture.literal_frame(1)
        self.assertEqual(len(raw), 110976)
        fixture.validate_storage(raw)
        mutant = bytearray(raw)
        mutant[-1] ^= 1
        with self.assertRaises(ValueError):
            fixture.validate_storage(mutant)
        # Literal expected tuples, independently frozen before this resolver.
        colors = ((230, 121, 50), (43, 160, 217), (140, 140, 140), (194, 130, 77))
        row = b''.join(bytes((*color, 255)) * 16 for color in colors)
        rgba = row * 578
        self.assertEqual(fixture.check_rgba(rgba, 0)['checked_rgb_pixels'], 36992)
        mutant = bytearray(rgba)
        mutant[-4] = 0
        with self.assertRaises(ValueError):
            fixture.check_rgba(mutant, 0)
        mutant = bytearray(rgba)
        mutant[-1] = 254
        with self.assertRaises(ValueError):
            fixture.check_rgba(mutant, 0)
        with self.assertRaises(ValueError):
            fixture.check_rgba(rgba, 1)


if __name__ == '__main__':
    unittest.main()
