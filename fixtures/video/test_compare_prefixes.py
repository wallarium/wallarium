"""Stored prefix facts/hash comparison needs no multi-GiB raw artifact read."""
import copy
import importlib.util
from pathlib import Path
import unittest

_SPEC = importlib.util.spec_from_file_location('compare_prefixes', Path(__file__).with_name('compare_prefixes.py'))
module = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(module)


class PrefixComparisonTests(unittest.TestCase):
    def test_identity_or_single_pixel_hash_timing_geometry_delta_is_explicit(self):
        case = {'decode': 'ok', 'integrity': 'verified', 'media_sha256': 'media',
                'prefix': {'info': {'color_assumptions': []}, 'frames': [
                    {'source_pts_ns': -300, 'pts_ns': 0, 'duration_ns': 40, 'width': 4,
                     'height': 2, 'stride': 16, 'bytes': 32}]},
                'frame_artifacts': [{'sha256': 'pixels'}]}
        frame = case['prefix']['frames'][0]
        case['prefix']['frames'] = [dict(frame, source_pts_ns=-300 + index * 40, pts_ns=index * 40) for index in range(16)]
        case['frame_artifacts'] = [{'sha256': f'pixels-{index}'} for index in range(16)]
        before = {f'{index:024x}': copy.deepcopy(case) for index in range(43)}
        after = copy.deepcopy(before)
        self.assertTrue(module.compare(before, after)['unchanged'])
        self.assertEqual(module.compare(before, after)['frames_compared'], 688)
        for field in ('frames', 'frame_artifacts'):
            for count in (0, 15):
                for side in ('before', 'after'):
                    incomplete = copy.deepcopy(before)
                    if field == 'frames':
                        incomplete[next(iter(incomplete))]['prefix']['frames'] = incomplete[next(iter(incomplete))]['prefix']['frames'][:count]
                    else:
                        incomplete[next(iter(incomplete))]['frame_artifacts'] = incomplete[next(iter(incomplete))]['frame_artifacts'][:count]
                    with self.assertRaisesRegex(ValueError, 'exact16'):
                        module.compare(incomplete if side == 'before' else before, incomplete if side == 'after' else after)
        ident = next(iter(after))
        after[ident]['frame_artifacts'][0]['sha256'] = 'different pixels'
        after[ident]['prefix']['frames'][0]['duration_ns'] += 1
        after[ident]['prefix']['frames'][0]['width'] += 1
        changed = module.compare(before, after)
        self.assertFalse(changed['unchanged'])
        self.assertEqual({item['field'] for item in changed['changed']}, {'rgba_sha256', 'duration_ns', 'width'})
        del after[ident]
        with self.assertRaisesRegex(ValueError, 'denominator'):
            module.compare(before, after)


if __name__ == '__main__':
    unittest.main()
