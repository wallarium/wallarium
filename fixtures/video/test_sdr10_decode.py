"""Pure preregistered SDR10 controls; no media/tool subprocess execution."""
import copy
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest import mock

import sdr10_decode as sdr


def rgba(case, frame):
    _,range_,standard=sdr.CASES[case]
    patches=sdr.LOCKED_RGB[(range_,standard)]
    patches=patches[frame:]+patches[:frame]
    return bytes(channel for _ in range(32) for x in range(64) for channel in (*patches[x//16],255))


def payload(directory, case):
    stages=[]
    for stage in range(3):
        records=[]
        for i in range(1 if stage==2 else 2):
            source=1 if stage==2 else i
            name=f'stage-{stage}-frame-{i}.rgba'
            (directory/name).write_bytes(rgba(case,source))
            records.append({'file':name,'alpha':'Opaque','source_pts_ns':source*100_000_000,
                'pts_ns':i*100_000_000,'duration_ns':100_000_000,'width':64,'height':32,'stride':256,'bytes':8192})
        stages.append({'stage':stage,'eof':True,'frames':records,'cycle_duration_ns':len(records)*100_000_000,
                       'children_after_eof':[]})
    return {'decode':'ok','error':None,'info':{'alpha':'Opaque','width':64,'height':32},
            'stages':stages,'stop':{'status':'joined_child_empty','children_after':[]}}


class Sdr10Tests(unittest.TestCase):
    def test_locked_math_and_real_lowbits_little_endian_planes(self):
        for case,(format_,range_,standard) in sdr.CASES.items():
            self.assertEqual(tuple(sdr.expected_rgb10(p,range_,standard) for p in sdr.patches(case,0)),
                             sdr.LOCKED_RGB[(range_,standard)])
            raw=sdr.literal_frame(case,0)
            self.assertEqual(len(raw),{'yuv420p10le':6144,'yuv422p10le':8192,'yuv444p10le':12288}[format_])
            values=struct.unpack('<'+'H'*(len(raw)//2),raw)
            self.assertIn(505,values)
            self.assertIn(337,values)
            self.assertIn(739,values)
            self.assertTrue(all(0<=v<=1023 for v in values))
            self.assertNotEqual(raw, sdr.literal_frame(case,1))
            # Actual 10-bit byte/lowbit mutation is detectable by the exact
            # storage oracle, not claimed detectable by tolerant RGBA8 output.
            changed=bytearray(raw)
            changed[-2]^=1
            self.assertNotEqual(bytes(changed),raw)
            self.assertNotEqual(struct.unpack('>H',struct.pack('<H',505))[0],505)
        color=(505,337,739)
        right=sdr.expected_rgb10(color,'tv','bt709')
        for wrong in [sdr.expected_rgb10(color,'pc','bt709'),sdr.expected_rgb10(color,'tv','smpte170m')]:
            self.assertGreaterEqual(max(abs(a-b) for a,b in zip(right,wrong)),8)

    def test_header_strict_depth_format_progressive_and_tags(self):
        raw={'streams':[{'width':64,'height':32,'codec_name':'ffv1','pix_fmt':'yuv420p10le',
            'bits_per_raw_sample':'10','field_order':'progressive','color_range':'tv','color_space':'bt709',
            'color_transfer':'iec61966-2-1','color_primaries':'bt709','r_frame_rate':'10/1'}]}
        self.assertEqual(sdr.validate_header('420-tv',raw),raw['streams'][0])
        for key,value in [('pix_fmt','yuv420p'),('bits_per_raw_sample','8'),('field_order','tt'),
                          ('color_range','pc'),('color_transfer','smpte2084'),('color_space','bt2020nc')]:
            wrong=copy.deepcopy(raw)
            wrong['streams'][0][key]=value
            with self.assertRaises(sdr.base.InventoryError):
                sdr.validate_header('420-tv',wrong)

    def test_numeric_margin_full_alpha_and_wrong_color_are_independent(self):
        data=rgba('444-tv',0)
        numeric=sdr.check_pixels(data,'444-tv',0)
        self.assertEqual(numeric['checked_rgb_interior_pixels'],768)
        self.assertEqual(numeric['full_shape_alpha_pixels'],2048)
        # RGB border is explicitly outside claim; alpha remains checked there.
        border=bytearray(data)
        border[0]^=255
        sdr.check_pixels(border,'444-tv',0)
        border[3]=0
        with self.assertRaises(sdr.base.InventoryError):
            sdr.check_pixels(border,'444-tv',0)
        wrong=bytearray(data)
        wrong[(4*64+4)*4]=4
        with self.assertRaisesRegex(sdr.base.InventoryError,'numeric'):
            sdr.check_pixels(wrong,'444-tv',0)
        with self.assertRaises(sdr.base.InventoryError):
            sdr.check_pixels(rgba('444-pc',0),'444-tv',0)

    def test_verify_pts_eof_restart_seek_cleanup_and_count(self):
        with tempfile.TemporaryDirectory() as temp:
            directory=Path(temp)
            proof=payload(directory,'444-tv')
            self.assertEqual(len(sdr.verify(proof,directory,'444-tv')),5)
            for stage,key,value in [(0,'source_pts_ns',1),(1,'pts_ns',1),(2,'alpha','Straight')]:
                wrong=copy.deepcopy(proof)
                wrong['stages'][stage]['frames'][0][key]=value
                with self.assertRaises(sdr.base.InventoryError):
                    sdr.verify(wrong,directory,'444-tv')
            wrong=copy.deepcopy(proof)
            wrong['stages'][2]['frames']=[]
            with self.assertRaises(sdr.base.InventoryError):
                sdr.verify(wrong,directory,'444-tv')
            wrong=copy.deepcopy(proof)
            wrong['stages'][0]['children_after_eof']=[123]
            with self.assertRaises(sdr.base.RetirementError):
                sdr.verify(wrong,directory,'444-tv')

    def test_candidate_mock_uses_same_retained_fd_distinct_mode(self):
        with tempfile.TemporaryDirectory() as temp:
            parent=Path(temp)
            path=parent/'media'
            path.write_bytes(b'owned')
            fd=sdr.base.secure_open(path)
            def owned(argv,retained,deadline,pass_fds,**kwargs):
                self.assertEqual(retained,fd)
                self.assertEqual(argv[-1],'sdr10-fixture')
                self.assertEqual(argv[2:5],['2','8000','40960'])
                self.assertTrue(kwargs['require_clean_exit'])
                return 0,json.dumps(payload(Path(argv[1]),'444-tv')).encode(),b''
            try:
                with mock.patch.object(sdr.base,'run_owned',side_effect=owned):
                    result=sdr.candidate('444-tv',fd,99,parent/'decoded',float('inf'))
                self.assertEqual(len(result['artifacts']),5)
            finally:
                sdr.os.close(fd)

    def test_first_generation_failure_stops_remaining_six_without_helper(self):
        with tempfile.TemporaryDirectory() as temp:
            root=Path(temp)
            fake=root/'tool'
            fake.write_bytes(b'owned')
            real_open=sdr.base.secure_open
            out=root/'report'
            identity=(1,2,3,4,5)
            with mock.patch('sys.argv',['sdr10_decode','--decoder',str(fake),'--output',str(out)]), \
                 mock.patch.object(sdr.signal,'signal'), \
                 mock.patch.object(sdr.base,'secure_open',side_effect=lambda path:real_open(fake)), \
                 mock.patch.object(sdr.base,'hash_fd',return_value=('a'*64,identity)), \
                 mock.patch.object(sdr.base,'run_owned',return_value=(0,b'version',b'')) as tools, \
                 mock.patch.object(sdr,'generate',side_effect=sdr.base.InventoryError('fixture failed')) as generation:
                self.assertEqual(sdr.main(),2)
            receipt=json.loads((out/'receipt.json').read_text())
            self.assertEqual(generation.call_count,1)
            self.assertEqual(tools.call_count,2)  # tool versions only, never helper
            self.assertEqual([r['status'] for r in receipt['results']],['FAILED']+['NOT_RUN']*6)
            self.assertFalse(receipt['complete'])

    def test_main_missing_helper_retains_all_seven_not_run(self):
        with tempfile.TemporaryDirectory() as temp:
            out=Path(temp)/'report'
            with mock.patch('sys.argv',['sdr10_decode','--decoder','/missing/sdr10','--output',str(out)]), \
                 mock.patch.object(sdr.signal,'signal'), \
                 mock.patch.object(sdr.base,'run_owned',side_effect=AssertionError('must not spawn')):
                self.assertEqual(sdr.main(),2)
            receipt=json.loads((out/'receipt.json').read_text())
            self.assertEqual(receipt['denominator'],7)
            self.assertFalse(receipt['complete'])
            self.assertEqual([r['status'] for r in receipt['results']],['NOT_RUN']*7)


    def test_sdr12_literal_depth_and_fixed_709_oracle_are_separate(self):
        cases = {f'{sub}-{range_}':(f'yuv{sub}p12le',range_,'bt709') for sub in ('420','422','444') for range_ in ('tv','pc')}
        with mock.patch.object(sdr,'DEPTH',12), mock.patch.object(sdr,'CASES',cases):
            for case,(pixel,range_,_) in cases.items():
                raw=sdr.literal_frame(case,0)
                values=struct.unpack('<'+'H'*(len(raw)//2),raw)
                self.assertIn(2021,values); self.assertIn(1349,values); self.assertIn(2957,values)
                self.assertTrue(all(0<=v<=4095 for v in values))
                self.assertEqual(sdr.check_pixels(rgba(case,0),case,0)['checked_rgb_interior_pixels'],768)
                facts=dict(width=64,height=32,codec_name='ffv1',pix_fmt=pixel,bits_per_raw_sample='12',field_order='progressive',color_range=range_,color_space='bt709',color_transfer='iec61966-2-1',color_primaries='bt709',r_frame_rate='10/1')
                sdr.validate_header(case,{'streams':[facts]})
                with self.assertRaises(sdr.base.InventoryError):
                    sdr.validate_header(case,{'streams':[dict(facts,bits_per_raw_sample='10')]})

class RgbHighDepthControls(unittest.TestCase):
    def test_native_layout_locked_output_and_full_pixel_guards(self):
        palette=((0,0,0),(255,255,255),(225,64,32),(255,0,255))
        expected=bytes(v for y in range(32) for x in range(64) for v in (*palette[x//16],255))
        for pixel,depth in [('gbrp10le',10),('gbrp12le',12),('gbrp16le',16),('rgb48le',16),('bgr48le',16)]:
            with mock.patch.object(sdr,'DEPTH',depth),mock.patch.object(sdr,'RGB_FORMAT',pixel),mock.patch.object(sdr,'CASES',{pixel:(pixel,'pc','gbr')}):
                raw=sdr.literal_frame(pixel,0)
                self.assertEqual(len(raw),12288)
                self.assertEqual(sdr.check_pixels(expected,pixel,0)['rgb_pixels_checked'],2048)
                facts=dict(width=64,height=32,codec_name='tiff' if pixel=='rgb48le' else 'rawvideo' if pixel=='bgr48le' else 'ffv1',pix_fmt=pixel,bits_per_raw_sample=str(depth),field_order='progressive',color_range='pc',color_space='gbr',color_transfer='iec61966-2-1',color_primaries='bt709',r_frame_rate='10/1')
                if pixel=='rgb48le':
                    facts.pop('color_range')
                sdr.validate_header(pixel,{'streams':[facts]})
                with self.assertRaises(sdr.base.InventoryError):
                    sdr.validate_header(pixel,{'streams':[dict(facts,pix_fmt='gbrp')]})
                wrong=bytearray(expected); wrong[-4]=10
                with self.assertRaises(sdr.base.InventoryError):
                    sdr.check_pixels(wrong,pixel,0)
                if pixel=='gbrp10le':
                    self.assertEqual(struct.unpack_from('<H',raw,(32*64*2)*2+32*2)[0],901)
                elif pixel=='rgb48le':
                    self.assertEqual(struct.unpack_from('<3H',raw,32*6),(57825,16449,8225))
                elif pixel=='bgr48le':
                    self.assertEqual(struct.unpack_from('<3H',raw,32*6),(8225,16449,57825))


class SemiplanarStorageControls(unittest.TestCase):
    def test_real_semiplanar_layout_and_planar_substitution_refusal(self):
        for pixel,depth in [('p010le',10),('p012le',12)]:
            with mock.patch.object(sdr,'DEPTH',depth),mock.patch.object(sdr,'SEMIPLANAR',pixel),mock.patch.object(sdr,'CASES',{pixel:(pixel,'tv','bt709')}):
                raw=sdr.literal_frame(pixel,0)
                self.assertEqual(len(raw),6144)
                self.assertEqual(struct.unpack_from('<H',raw,0)[0],4096)
                # Four16px luma bands correspond to four8-texel UV bands;
                # colored fourth band starts at chroma x24, not neutral x16.
                self.assertEqual(struct.unpack_from('<2H',raw,4096+24*4),
                                 (337*64,739*64) if depth==10 else (1349*16,2957*16))
                facts=dict(width=64,height=32,codec_name='rawvideo',pix_fmt=pixel,field_order='progressive',color_range='tv',color_space='bt709',color_transfer='iec61966-2-1',color_primaries='bt709',r_frame_rate='10/1')
                sdr.validate_header(pixel,{'streams':[facts]})
                for wrong in ('yuv420p10le','yuv420p12le','rgb24'):
                    with self.assertRaises(sdr.base.InventoryError):
                        sdr.validate_header(pixel,{'streams':[dict(facts,pix_fmt=wrong)]})


if __name__=='__main__':
    unittest.main()
