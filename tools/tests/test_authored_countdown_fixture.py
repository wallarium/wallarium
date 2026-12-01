import importlib.util
from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
spec = importlib.util.spec_from_file_location('authored_countdown_fixture', ROOT / 'authored_countdown_fixture.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class AuthoredCountdownFixtureTests(unittest.TestCase):
    def test_object_slice_keeps_nested_utf8_source_and_whitespace_exact(self):
        raw = '{ "id" : 38, "text": {"script":"let a = \\"Б\\";", "value":"Initial"} }'.encode()
        scene = b'{"camera":{},"objects":[{"id":13}, {"id":23}, \n' + raw + b'\n]}'
        actual, obj = m.object_bytes(scene, 2)
        self.assertEqual(actual, raw)
        self.assertEqual(obj['id'], 38)
        self.assertEqual(obj['text']['script'], 'let a = "Б";')

    def test_derivation_refuses_unqualified_scene(self):
        with self.assertRaisesRegex(ValueError, 'scene hash mismatch'):
            m.derive(b'{"objects":[]}')

    def test_missing_or_truncated_object_refuses(self):
        for scene in [b'{}', b'{"objects":[{"id":1}]}', b'{"objects":[']:
            with self.assertRaises(ValueError):
                m.object_bytes(scene, 2)
