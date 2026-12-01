"""Focused pure VP9-alpha proof controls, with no process/media/device use."""
import copy
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import vp9_alpha_decode as proof


class Vp9AlphaControls(unittest.TestCase):
    def test_literal_yuva_and_locked_independent_color(self):
        for index in (0, 1):
            data = proof.literal_frame(index)
            self.assertEqual(len(data), 10240)
            self.assertEqual(set(data[6144:]), {0, 64, 128, 255})
            self.assertEqual(proof.check_pixels(proof.expected_rgba(index), index)['rgb_pixels_checked'], 4096)
        self.assertEqual(proof.literal_frame(0)[32], 126)
        self.assertEqual(proof.literal_frame(0)[4096 + 16], 84)
        self.assertEqual(proof.literal_frame(0)[5120 + 16], 184)
        self.assertEqual(proof.RGB[2], (228, 108, 35))
        self.assertEqual(proof.color.oracle.expected_rgb((126, 84, 184), 'bt709', False), proof.RGB[2])

    def test_full_pixels_reject_opaque_doublepremul_wrong_color_and_tail(self):
        expected = proof.expected_rgba(0)
        for mutate in ('opaque', 'premultiply', 'wrong_color', 'tail'):
            data = bytearray(expected)
            if mutate == 'opaque':
                data[3::4] = bytes([255]) * 4096
            elif mutate == 'premultiply':
                for offset in range(0, len(data), 4):
                    for channel in range(3):
                        data[offset + channel] = data[offset + channel] * data[offset + 3] // 255
            elif mutate == 'wrong_color':
                data[32 * 4] = 0
            else:
                data[-2] = 0
            with self.assertRaises(proof.base.InventoryError, msg=mutate):
                proof.check_pixels(data, 0)
        matte = proof.black_matte(0)
        self.assertEqual(set(matte[3::4]), {255})
        # A colored alpha0 source remains colored in raw oracle, but black in composition.
        self.assertEqual(expected[32 * 4:32 * 4 + 4], bytes((228, 108, 35, 0)))
        self.assertEqual(matte[32 * 4:32 * 4 + 4], bytes((0, 0, 0, 255)))
        offset = (16 * 64 + 16) * 4  # white at alpha64
        self.assertEqual(matte[offset:offset + 4], bytes((64, 64, 64, 255)))
        self.assertGreaterEqual(64 - (64 * 64 + 127) // 255, 8)  # double premultiply
        self.assertGreaterEqual(255 - 64, 8)  # forced opaque

    def test_header_summary_and_marker_are_both_strict(self):
        facts = dict(width=64, height=64, codec_name='vp9', pix_fmt='yuv420p',
                     field_order='progressive', sample_aspect_ratio='1:1', color_space='bt709',
                     color_range='tv', color_transfer='iec61966-2-1', color_primaries='bt709',
                     tags={'ALPHA_MODE':'1'})
        self.assertEqual(proof.validate_header({'streams':[facts]}), facts)
        for key, value in [('pix_fmt','yuva420p'), ('field_order','unknown'),
                           ('tags',{'alpha_mode':'0'}), ('tags',{'alpha_mode':True}),
                           ('tags',{'alpha_mode':'1','ALPHA_MODE':'0'})]:
            wrong = dict(facts, **{key:value})
            with self.assertRaises(proof.base.InventoryError):
                proof.validate_header({'streams':[wrong]})

    def test_actual_driver_verifies_all_stages_and_refuses_pts_and_stop(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            stages = []
            for stage in range(3):
                frames = []
                count = 1 if stage == 2 else 2
                for index in range(count):
                    source = 1 if stage == 2 else index
                    name = f'stage-{stage}-frame-{index}.rgba'
                    (directory / name).write_bytes(proof.expected_rgba(source))
                    frames.append(dict(file=name, alpha='Straight', source_pts_ns=source * 100_000_000,
                                       pts_ns=index * 100_000_000, duration_ns=100_000_000,
                                       width=64, height=64, stride=256, bytes=16384))
                stages.append(dict(stage=stage, eof=True, children_after_eof=[], frames=frames,
                                   cycle_duration_ns=count * 100_000_000))
            payload = dict(decode='ok', error=None, info=dict(alpha='Straight', width=64, height=64,
                           codec='vp9', color_assumptions=[]), stages=stages,
                           stop=dict(status='joined_child_empty', children_after=[]))
            self.assertEqual(len(proof.verify(payload, directory)), 5)
            wrong = copy.deepcopy(payload)
            wrong['stages'][2]['frames'][0]['source_pts_ns'] = 0
            with self.assertRaisesRegex(proof.base.InventoryError, 'exact_pts_shape'):
                proof.verify(wrong, directory)
            wrong = copy.deepcopy(payload)
            wrong['stop']['children_after'] = [123]
            with self.assertRaises(proof.base.RetirementError):
                proof.verify(wrong, directory)
            rejected = dict(decode='failed', error=dict(kind='backend'), stages=[],
                            vp9_alpha_failure=dict(backend='ffmpeg', exit_code=234),
                            stop=dict(status='joined_child_empty', children_after=[]))
            with tempfile.TemporaryFile() as media:
                with patch.object(proof.base, 'run_owned', return_value=(0, json.dumps(rejected).encode(), b'')):
                    result = proof.candidate(media.fileno(), media.fileno(), directory / 'negative',
                                             float('inf'), marker_only=True)
                    self.assertTrue(result['expected_rejection'])
                with patch.object(proof.base, 'run_owned', return_value=(0, json.dumps(payload).encode(), b'')):
                    with self.assertRaisesRegex(proof.base.InventoryError, 'must_fail_without_output'):
                        proof.candidate(media.fileno(), media.fileno(), directory / 'false-opaque',
                                        float('inf'), marker_only=True)
                invalid = [(2, rejected), (-9, rejected), (0, payload),
                           (0, dict(rejected, vp9_alpha_failure=dict(backend="ffmpeg",exit_code=1)))]
                for kind in ('timeout', 'io', 'cancelled', 'protocol', 'unsupported'):
                    invalid.append((0, dict(rejected, error=dict(kind=kind))))
                invalid.append((0, dict(rejected, vp9_alpha_failure=dict(backend='ffmpeg', exit_code=True))))
                invalid.append((0, dict(rejected, vp9_alpha_failure=None)))
                for index, (code, failed) in enumerate(invalid):
                    with self.subTest(code=code, payload=failed), patch.object(proof.base, 'run_owned',
                            return_value=(code, json.dumps(failed).encode(), b'')):
                        with self.assertRaisesRegex(proof.base.InventoryError, 'must_fail_without_output'):
                            proof.candidate(media.fileno(), media.fileno(), directory / f'unrelated-{index}',
                                            float('inf'), marker_only=True)

    def test_vp8_and_yuva_profiles_keep_independent_pixels_and_storage_bounds(self):
        for pixel, size in [('yuva420p',10240),('yuva422p',12288),('yuva444p',16384)]:
            self.assertEqual(len(proof.literal_frame(0,pixel)),size)
            self.assertEqual(set(proof.literal_frame(0,pixel)[-4096:]),{0,64,128,255})
        reference = proof.literal_frame(0)[-4096:] + proof.literal_frame(1)[-4096:]
        proof.check_pixels(proof.expected_rgba(0),0,'vp8',reference)
        wrong = bytearray(proof.expected_rgba(0)); wrong[3] = 255
        with self.assertRaises(proof.base.InventoryError):
            proof.check_pixels(wrong,0,'vp8',reference)
        facts = dict(width=64,height=64,codec_name='ffv1',pix_fmt='yuva422p',field_order='progressive',sample_aspect_ratio='1:1',color_space='bt709',color_range='tv',color_transfer='iec61966-2-1',color_primaries='bt709')
        proof.validate_header({'streams':[facts]},'ffv1-yuva8','yuva422p')
        with self.assertRaises(proof.base.InventoryError):
            proof.validate_header({'streams':[dict(facts,pix_fmt='yuv422p')]},'ffv1-yuva8','yuva422p')
        # Exercise real VP8 storage checker with mocked tool delivery only.
        stream = dict(facts,codec_name='vp8',pix_fmt='yuv420p',tags={'alpha_mode':'1'})
        authored = proof.literal_frame(0)+proof.literal_frame(1)
        with patch.object(proof.color,'tool',side_effect=[(json.dumps({'streams':[stream]}).encode(),{}),(authored,{})]):
            stored = proof.preflight('vp8-webm',0,float('inf'),'vp8')
        self.assertEqual(bytes.fromhex(stored['stored_alpha_reference_hex']),reference)
        opaque = bytearray(authored); opaque[6144:10240] = bytes([255])*4096
        with patch.object(proof.color,'tool',side_effect=[(json.dumps({'streams':[stream]}).encode(),{}),(bytes(opaque),{})]):
            with self.assertRaisesRegex(proof.base.InventoryError,'lossy_storage_bound'):
                proof.preflight('vp8-webm',0,float('inf'),'vp8')



class Yuva10Controls(unittest.TestCase):
    def test_exact_storage_depth_and_independent_alpha_reduction(self):
        import struct
        for pixel,size in [('yuva420p10le',20480),('yuva422p10le',24576),('yuva444p10le',32768)]:
            raw=proof.literal_frame(0,pixel)
            self.assertEqual(len(raw),size)
            self.assertEqual(set(struct.unpack('<4096H',raw[-8192:])),{0,257,514,1023})
            self.assertEqual(struct.unpack_from('<H',raw,64)[0],504)
            facts=dict(width=64,height=64,codec_name='ffv1',pix_fmt=pixel,bits_per_raw_sample='10',field_order='progressive',sample_aspect_ratio='1:1',color_space='bt709',color_range='tv',color_transfer='iec61966-2-1',color_primaries='bt709')
            proof.validate_header({'streams':[facts]},'ffv1-yuva10',pixel)
            with self.assertRaises(proof.base.InventoryError):
                proof.validate_header({'streams':[dict(facts,pix_fmt=pixel.replace('10le',''))]},'ffv1-yuva10',pixel)
        expected=proof.expected_rgba(0)
        proof.check_pixels(expected,0,'ffv1-yuva10')
        wrong=bytearray(expected); wrong[3]=1
        with self.assertRaises(proof.base.InventoryError):
            proof.check_pixels(wrong,0,'ffv1-yuva10')
        at=(16*64)*4+3
        wrong=bytearray(expected); wrong[at]=66
        with self.assertRaises(proof.base.InventoryError):
            proof.check_pixels(wrong,0,'ffv1-yuva10')


class Vp9SarControls(unittest.TestCase):
    def test_horizontal_alpha_oracle_fixed_mode_and_lifecycle(self):
        raw=proof.literal_frame(0,'yuva420p',True)
        self.assertEqual(raw[6144+16],0)  # hidden white, not transparent black-only fixture
        self.assertEqual(raw[16],235)
        expected=proof.expected_sar_rgba(0)
        self.assertEqual(len(expected),32768)
        for x,rgba in [(31,(0,0,0,48)),(32,(0,0,0,16)),(33,(0,0,0,0)),
                       (63,(228,108,35,32)),(64,(228,108,35,96))]:
            self.assertEqual(tuple(expected[x*4:x*4+4]),rgba)
        proof.check_pixels(expected,0,'vp9-sar')
        for x,rgba in [(33,(255,255,255,0)),(63,(248,218,200,32)),
                       (63,(29,14,4,32)),(63,(228,108,35,255))]:
            wrong=bytearray(expected); wrong[x*4:x*4+4]=bytes(rgba)
            with self.assertRaises(proof.base.InventoryError):
                proof.check_pixels(wrong,0,'vp9-sar')
        facts=dict(width=64,height=64,codec_name='vp9',pix_fmt='yuv420p',field_order='progressive',sample_aspect_ratio='2:1',color_space='bt709',color_range='tv',color_transfer='iec61966-2-1',color_primaries='bt709',tags={'alpha_mode':'1'})
        proof.validate_header({'streams':[facts]},'vp9-sar')
        with self.assertRaises(proof.base.InventoryError):
            proof.validate_header({'streams':[dict(facts,sample_aspect_ratio='1:1')]},'vp9-sar')
        with tempfile.TemporaryDirectory() as temp:
            directory=Path(temp)/'decoded'; directory.mkdir()
            stages=[]
            for stage in range(3):
                frames=[]
                for index in range(1 if stage==2 else 2):
                    source=1 if stage==2 else index
                    name=f'stage-{stage}-frame-{index}.rgba'
                    (directory/name).write_bytes(proof.expected_sar_rgba(source))
                    frames.append(dict(file=name,alpha='Straight',source_pts_ns=source*100_000_000,pts_ns=index*100_000_000,duration_ns=100_000_000,width=128,height=64,stride=512,bytes=32768))
                stages.append(dict(stage=stage,eof=True,children_after_eof=[],cycle_duration_ns=len(frames)*100_000_000,frames=frames))
            payload=dict(decode='ok',error=None,stop=dict(status='joined_child_empty',children_after=[]),info=dict(alpha='Straight',width=128,height=64,codec='vp9',color_assumptions=[]),stages=stages)
            self.assertEqual(len(proof.verify(payload,directory,'vp9-sar')),5)
            stages[2]['frames'][0]['source_pts_ns']=0
            with self.assertRaises(proof.base.InventoryError):
                proof.verify(payload,directory,'vp9-sar')
            rejected=dict(decode='failed',error=dict(kind='backend'),vp9_alpha_failure=dict(backend='ffmpeg',exit_code=234),stages=[],stop=dict(status='joined_child_empty',children_after=[]))
            with tempfile.TemporaryFile() as media, patch.object(proof.base,'run_owned',return_value=(0,json.dumps(rejected).encode(),b'')) as run:
                proof.candidate(media.fileno(),media.fileno(),Path(temp)/'negative',float('inf'),marker_only=True,profile='vp9-sar')
                self.assertEqual(run.call_args.args[0][-2:],['163840','vp9-alpha-sar-fixture'])


if __name__ == '__main__':
    unittest.main()
