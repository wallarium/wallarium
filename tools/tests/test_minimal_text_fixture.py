import importlib.util
from pathlib import Path
import struct
import unittest

spec = importlib.util.spec_from_file_location('minimal_text_fixture', Path(__file__).resolve().parents[1] / 'minimal_text_fixture.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def string(value):
    value = value.encode()
    return struct.pack('<I', len(value)) + value


def package(name='scene.json', payload=b'{}', offset=0, size=None):
    return string('PKGV0006') + struct.pack('<I', 1) + string(name) + struct.pack('<II', offset, len(payload) if size is None else size) + payload


class MinimalFixtureTests(unittest.TestCase):
    def test_payload_and_range_validation(self):
        self.assertEqual(m.scene_bytes(package()), b'{}')
        for bad in [package(offset=1), package(size=999), package('../scene.json'), package('scene.json', b'', size=1), b'', package()[:14]]:
            with self.assertRaises(ValueError):
                m.scene_bytes(bad)

    def test_stock_hash_prevents_changed_or_synthetic_programs(self):
        with self.assertRaisesRegex(ValueError, 'scene hash mismatch'):
            m.qualify(b'{"objects":[]}')

    def test_truncation_never_reads_outside_package(self):
        original = package()
        for end in range(len(original)):
            with self.assertRaises(ValueError):
                m.scene_bytes(original[:end])
