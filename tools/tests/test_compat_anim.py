from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).parents[1]))
import compat_anim as anim
import compat_run as runner

try:
    from PIL import Image, ImageDraw
except ImportError:  # pragma: no cover - the host python ships Pillow
    Image = None


def raw_tex(storage, logical, pixels, compressed=None):
    """TEXB0003 raw RGBA8 texture; `compressed` is an LZ4 block of `pixels`."""
    data = b'TEXV0005\0TEXI0001\0'
    data += struct.pack('<7I', 0, 2, storage[0], storage[1], logical[0], logical[1], 0)
    payload = compressed if compressed is not None else pixels
    data += b'TEXB0003\0' + struct.pack('<IiI', 1, -1, 1)
    data += struct.pack('<IIIII', storage[0], storage[1], 1 if compressed is not None else 0,
                        len(pixels), len(payload))
    return data + payload


class Lz4Tests(unittest.TestCase):
    def test_literals_and_overlapping_match(self):
        # 3 literals "abc", then a match at offset 3 of length 4+5=9 (overlapping), then a final literal.
        block = bytes([0x35]) + b'abc' + struct.pack('<H', 3) + bytes([0x10]) + b'z'
        self.assertEqual(anim.lz4_block(block, 13), b'abcabcabcabcz')

    def test_rejects_bad_offset_and_size(self):
        with self.assertRaises(ValueError):
            anim.lz4_block(bytes([0x10]) + b'a' + struct.pack('<H', 9), 10)
        with self.assertRaises(ValueError):
            anim.lz4_block(bytes([0x30]) + b'abc', 2)


@unittest.skipIf(Image is None, 'Pillow unavailable')
class MaskTests(unittest.TestCase):
    def test_padded_mask_is_cropped_to_logical_extent(self):
        # 4x2 storage around a 3x1 mask; red marks the pixel index.
        pixels = b''.join(bytes([i * 10, 0, 0, 255]) for i in range(8))
        compressed = bytes([0xF0, 32 - 15]) + pixels  # one literal run of 32 bytes
        for tex in (raw_tex((4, 2), (3, 1), pixels), raw_tex((4, 2), (3, 1), pixels, compressed)):
            mask = anim.decode_tex_mask(tex)
            self.assertEqual(mask.size, (3, 1))
            self.assertEqual(list(mask.tobytes()), [0, 10, 20])

    def test_block_compressed_formats_are_skipped(self):
        tex = bytearray(raw_tex((4, 4), (4, 4), bytes(64)))
        tex[18:22] = struct.pack('<I', 7)  # DXT1
        self.assertIsNone(anim.decode_tex_mask(bytes(tex)))


@unittest.skipIf(Image is None, 'Pillow unavailable')
class EffectTests(unittest.TestCase):
    """Winter Comfy shape: ripple mask on the pond (bottom), animation on the wall (middle)."""

    def setUp(self):
        mask = Image.new('L', (100, 100), 0)
        ImageDraw.Draw(mask).rectangle((10, 75, 90, 95), fill=255)
        self.masks = [{'effect': 'waterripple', 'object': 13, 'rect': (0, 0, 1920, 1080), 'mask': mask}]

    def diff_with_band(self, top, bottom):
        diff = Image.new('L', (1280, 720), 0)
        ImageDraw.Draw(diff).rectangle((200, top, 1100, bottom), fill=40)
        return diff

    def test_animation_outside_ripple_mask_is_mismatch(self):
        report = anim.effect_report(self.diff_with_band(260, 340), self.masks, (1920, 1080))
        self.assertEqual(report['effects'][0]['coverage'], 0.0)
        self.assertEqual(len(report['mismatch']), 1)
        self.assertIn('waterripple #13', report['mismatch'][0])
        self.assertLess(report['area']['centroid'][1], 0.5)

    def test_animation_inside_ripple_mask_passes(self):
        report = anim.effect_report(self.diff_with_band(560, 670), self.masks, (1920, 1080))
        self.assertGreater(report['effects'][0]['coverage'], 0.5)
        self.assertEqual(report['mismatch'], [])
        self.assertAlmostEqual(report['effects'][0]['mask_centroid'][1], 0.85, delta=0.02)

    def test_cover_crop_places_scene_rows_on_a_taller_output(self):
        scale, ox, oy = anim.cover((1920, 1080), (2880, 1800))
        self.assertAlmostEqual(scale, 1800 / 1080)
        self.assertAlmostEqual(oy, 0)
        self.assertLess(ox, 0)


class Files:
    def __init__(self, presets):
        self.presets = presets

    def json(self, name):
        return self.presets.get(name)


def snow(vy_min, vy_max, operators=()):
    return {'initializer': [{'name': 'lifetimerandom', 'min': 15, 'max': 23},
                            {'name': 'velocityrandom', 'min': f'-10 {vy_min} 0', 'max': f'-37 {vy_max} 0'}],
            'operator': [{'name': 'movement', 'gravity': '0 0 0'}] + [{'name': op} for op in operators]}


class ParticleExpectationTests(unittest.TestCase):
    def scene(self, *objects):
        return {'objects': list(objects)}

    def test_negative_y_velocity_falls_and_slow_rotated_shafts_are_ignored(self):
        files = Files({'snow.json': snow(-50, -90),
                       'shafts.json': {'initializer': [{'name': 'velocityrandom', 'min': '-20 0 0',
                                                        'max': '-5 10 0'}]}})
        scene = self.scene({'particle': 'snow.json'},
                           {'particle': 'shafts.json', 'angles': '0 0 0.413'})
        self.assertEqual(anim.particle_expectation(files, scene)[0], 1)

    def test_gravity_and_rising_systems(self):
        embers = {'initializer': [{'name': 'velocityrandom', 'min': '0 20 0', 'max': '0 40 0'}]}
        files = Files({'embers.json': embers, 'snow.json': snow(-50, -90)})
        self.assertEqual(anim.particle_expectation(files, self.scene({'particle': 'embers.json'}))[0], -1)
        mixed = self.scene({'particle': 'embers.json'}, {'particle': 'snow.json'})
        self.assertEqual(anim.particle_expectation(files, mixed)[0], 0, 'opposite systems: no verdict')

    def test_unpredictable_operators_disable_the_verdict(self):
        files = Files({'snow.json': snow(-50, -90, ['turbulence'])})
        self.assertEqual(anim.particle_expectation(files, self.scene({'particle': 'snow.json'}))[0], 0)


@unittest.skipIf(Image is None, 'Pillow unavailable')
class ParticleMotionTests(unittest.TestCase):
    def frames(self, step):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        paths = []
        for index in range(2):
            image = Image.new('RGB', (640, 360), (20, 30, 40))
            draw = ImageDraw.Draw(image)
            for k in range(60):
                x, y = 20 + (k * 97) % 600, 40 + (k * 53) % 260 + index * step
                draw.ellipse((x - 2, y - 2, x + 2, y + 2), fill=(255, 255, 255))
            path = Path(tmp.name) / f'{index}.png'
            image.save(path)
            paths.append(path)
        return paths

    def test_rising_dots_against_falling_scene_are_mismatch(self):
        dots = anim.moving_dots(*self.frames(-4))
        motion = anim.particle_motion(dots[0], dots[1], 12)
        self.assertLess(motion['median_dy'], -3)
        self.assertIn('move up', anim.particle_verdict(1, motion))
        self.assertIsNone(anim.particle_verdict(-1, motion))
        self.assertIsNone(anim.particle_verdict(0, motion))

    def test_falling_dots_pass(self):
        dots = anim.moving_dots(*self.frames(4))
        motion = anim.particle_motion(dots[0], dots[1], 12)
        self.assertGreater(motion['median_dy'], 3)
        self.assertIsNone(anim.particle_verdict(1, motion))


class ClassAndBaselineTests(unittest.TestCase):
    def test_mismatch_is_its_own_class(self):
        record = {'inspect': {}, 'captures': [{'stats': {'luma_std': 30, 'colors': 100}}],
                  'animation': {'mismatch': ['particles move up']}}
        self.assertEqual(runner.auto_class(record), ('ANIM-MISMATCH', 'particles move up'))
        record['animation']['mismatch'] = []
        self.assertEqual(runner.auto_class(record)[0], 'RENDERED')

    def test_baseline_shift_compares_grids_and_centroids(self):
        current = {'diff_grid': [0] * 4, 'area': {'centroid': [0.5, 0.8]}}
        old = {'diff_grid': [40] * 4, 'area': {'centroid': [0.5, 0.4]}}
        self.assertEqual(anim.baseline_shift(current, old), {'grid_change': 40.0, 'centroid_shift': 0.4})
        self.assertIsNone(anim.baseline_shift(current, {}))


if __name__ == '__main__':
    unittest.main()
