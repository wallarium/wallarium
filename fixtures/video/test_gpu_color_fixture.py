"""Pure source controls. No FFmpeg/device/subprocess is run by this suite."""
import copy
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
import gpu_color_fixture as fixture


def header():
    return {'streams':[{'width':64,'height':64,'codec_name':'h264','pix_fmt':'yuv420p',
       'field_order':'progressive','sample_aspect_ratio':'1:1','chroma_location':'left',
       'color_space':'bt709','color_transfer':'bt709','color_primaries':'bt709','color_range':'tv'}]}


class GpuColorFixtureTests(unittest.TestCase):
    def test_literal_planes_preserve_edges_and_two_luma_values(self):
        first=fixture.literal(0); second=fixture.literal(1)
        self.assertEqual(len(first),6144)
        self.assertEqual(first[:4096],bytes([126])*4096)
        self.assertEqual(second[:4096],bytes([103])*4096)
        self.assertEqual(first[4096:4105],bytes([84]*8+[168]))
        self.assertEqual(first[4096+16*32:4096+16*32+9],bytes([96]*8+[128]))
        self.assertEqual(first[5120:5129],bytes([184]*8+[72]))
        self.assertEqual(first[4096:],second[4096:])

    def test_header_requires_explicit_every_fact_and_no_rotation(self):
        fixture.validate_header(header())
        for key in header()['streams'][0]:
            bad=header();bad['streams'][0][key]=None
            with self.assertRaises(fixture.base.InventoryError):fixture.validate_header(bad)
        for changed in ({'width':65},{'pix_fmt':'yuv444p'},{'chroma_location':'center'},
                        {'color_transfer':'iec61966-2-1'},{'side_data_list':[{'rotation':180}]}):
            bad=header();bad['streams'][0].update(changed)
            with self.assertRaises(fixture.base.InventoryError):fixture.validate_header(bad)

    def test_generation_argv_is_lossless_420_with_explicit_tags(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory=Path(tmp)
            def tool(argv,fd,deadline,**kwargs):
                self.assertEqual(argv[0],'/usr/bin/ffmpeg')
                self.assertEqual(argv[argv.index('-qp')+1],'0')
                self.assertEqual(argv[argv.index('-pix_fmt')+1],'yuv420p')
                self.assertEqual(argv[argv.index('-chroma_sample_location')+1],'left')
                self.assertNotIn('-hwaccel',argv)
                Path(argv[-1]).write_bytes(b'controlled encoded placeholder')
                return b'',{'cleanup':True}
            with mock.patch.object(fixture.color,'tool',side_effect=tool):
                encoded,_=fixture.generate(directory,123)
            self.assertTrue(encoded.is_file())
            self.assertEqual((directory/'literal.yuv420p').read_bytes(),fixture.literal(0)+fixture.literal(1))

    def test_preflight_exact_roundtrip_and_mutation_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'fixture.mkv';path.write_bytes(b'controlled')
            for mutate in (False,True):
                planes=bytearray(fixture.literal(0)+fixture.literal(1))
                if mutate:planes[-1]^=1
                with mock.patch.object(fixture.color,'tool',side_effect=[
                    (json.dumps(header()).encode(),{}),(bytes(planes),{})]):
                    if mutate:
                        with self.assertRaisesRegex(fixture.base.InventoryError,'literal_storage_mismatch'):
                            fixture.preflight(path,123)
                    else:self.assertEqual(fixture.preflight(path,123)['literal_bytes'],12288)

    def test_first_generation_failure_persists_incomplete_and_never_probes(self):
        with tempfile.TemporaryDirectory() as tmp:
            output=Path(tmp)/'fresh'
            with mock.patch.object(fixture,'generate',side_effect=fixture.base.InventoryError('controlled first failure')),\
                 mock.patch.object(fixture,'preflight') as later:
                self.assertEqual(fixture.main(['--output',str(output)]),1)
                later.assert_not_called()
            receipt=json.loads((output/'receipt.json').read_text())
            self.assertFalse(receipt['complete'])
            self.assertIn('controlled first failure',receipt['error'])

if __name__=='__main__':
    unittest.main()
