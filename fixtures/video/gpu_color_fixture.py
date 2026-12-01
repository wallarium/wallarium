#!/usr/bin/env python3
"""Bounded storage preflight only. GPU/Video/App proof is a separate ignored test.

The 64x64 codec fixture expands the registered 8x4 palette spatially. It does
not imply hardware admission/support for lossless H264. Software NV12 opt-in is
intentional; default Software remains RGBA. No alpha/HDR/odd extent claim.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import time

import color_inventory as color
base = color.base
UV = ((84,184),(168,72),(128,128),(96,160))
EXPECTED = (((230,121,50),(43,160,217),(140,140,140),(194,130,77)),
            ((207,96,21),(2,135,193),(115,115,115),(169,106,50)))
SOURCE_FILES = (Path(__file__),Path(color.__file__),Path(color.oracle.__file__),
                Path(color.decode.__file__),Path(base.__file__),base._RUNNER_PATH)


def literal(index):
    """Planar420 source; exact lossless roundtrip is independently required."""
    if type(index) is not int or index not in (0,1):
        raise base.InventoryError('fixture_index')
    y=bytes((126 if index==0 else 103,))*4096
    chroma=[UV[(x//8) if row<16 else 3-x//8] for row in range(32) for x in range(32)]
    return y+bytes(p[0] for p in chroma)+bytes(p[1] for p in chroma)


def validate_header(raw):
    streams=raw.get('streams') if isinstance(raw,dict) else None
    if not isinstance(streams,list) or len(streams)!=1 or not isinstance(streams[0],dict):
        raise base.InventoryError('gpu_color_header_stream')
    stream=streams[0]
    expected={'width':64,'height':64,'codec_name':'h264','pix_fmt':'yuv420p',
              'field_order':'progressive','sample_aspect_ratio':'1:1','chroma_location':'left',
              'color_space':'bt709','color_transfer':'bt709','color_primaries':'bt709','color_range':'tv'}
    if any(type(stream.get(k)) is not type(v) or stream.get(k)!=v for k,v in expected.items()):
        raise base.InventoryError('gpu_color_header_facts:'+json.dumps(stream,sort_keys=True))
    tags=stream.get('tags') or {}
    if not isinstance(tags,dict):
        raise base.InventoryError('gpu_color_header_tags')
    if stream.get('side_data_list') not in (None,[]) or tags.get('rotate') is not None:
        raise base.InventoryError('gpu_color_spatial_metadata')
    return stream


def generate(directory,deadline):
    raw=directory/'literal.yuv420p'
    raw.write_bytes(literal(0)+literal(1))
    encoded=directory/'explicit-709-left.mkv'
    argv=['/usr/bin/ffmpeg','-nostdin','-v','error','-max_alloc','67108864',
          '-threads','1','-filter_threads','1','-f','rawvideo','-pixel_format','yuv420p',
          '-video_size','64x64','-framerate','50','-i','/proc/self/fd/0',
          '-frames:v','2','-an','-sn','-dn','-c:v','libx264','-threads','1',
          '-qp','0','-preset','ultrafast','-pix_fmt','yuv420p',
          '-vf','setsar=1,setparams=range=tv:colorspace=bt709:color_trc=bt709:color_primaries=bt709',
          '-color_range','tv','-colorspace','bt709','-color_trc','bt709','-color_primaries','bt709',
          '-chroma_sample_location','left','-f','matroska','-fs','1048576',str(encoded)]
    fd=base.secure_open(raw)
    try:
        _,witness=color.tool(argv,fd,deadline)
    finally:
        os.close(fd)
    if not encoded.is_file() or not 0<encoded.stat().st_size<=1048576:
        raise base.InventoryError('gpu_color_fixture_cap')
    return encoded,witness


def preflight(encoded,deadline):
    fd=base.secure_open(encoded)
    try:
        header,probe=color.tool(['/usr/bin/ffprobe','-v','error','-threads','1',
          '-max_alloc','67108864','-probesize','8388608','-analyzeduration','2000000',
          '-protocol_whitelist','file,pipe','-format_whitelist','matroska',
          '-select_streams','v:0','-show_entries',
          'stream=width,height,codec_name,pix_fmt,field_order,sample_aspect_ratio,chroma_location,color_space,color_range,color_transfer,color_primaries:stream_tags=rotate:stream_side_data=side_data_type,rotation,displaymatrix',
          '-of','json','-i','/proc/self/fd/0'],fd,deadline,output_cap=65536)
        facts=validate_header(json.loads(header))
        planes,roundtrip=color.tool(['/usr/bin/ffmpeg','-nostdin','-v','error','-threads','1',
          '-max_alloc','67108864','-noautorotate','-protocol_whitelist','file,pipe',
          '-format_whitelist','matroska','-i','/proc/self/fd/0','-map','0:v:0',
          '-frames:v','3','-an','-sn','-dn','-pix_fmt','yuv420p','-f','rawvideo','pipe:1'],
          fd,deadline,output_cap=24576)
        if planes!=literal(0)+literal(1):
            raise base.InventoryError('gpu_color_literal_storage_mismatch')
        return {'facts':facts,'probe':probe,'roundtrip':roundtrip,
                'literal_bytes':len(planes),'literal_sha256':hashlib.sha256(planes).hexdigest()}
    finally:
        os.close(fd)


def main(argv=None):
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output',required=True,type=Path)
    args=parser.parse_args(argv)
    args.output.mkdir(parents=True,exist_ok=False)
    receipt={'scope':'STORAGE_PREFLIGHT_ONLY_NO_VIDEO_GPU_APP_PROOF','complete':False,
             'source_hashes':{str(p):hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}}
    try:
        deadline=time.monotonic()+60
        encoded,witness=generate(args.output,deadline)
        receipt.update(preflight(encoded,deadline),generation=witness,
                       encoded_sha256=hashlib.sha256(encoded.read_bytes()).hexdigest(),
                       encoded_path=str(encoded.resolve()),complete=True)
        (args.output/'project.json').write_text(json.dumps({'type':'video','file':encoded.name})+'\n')
        receipt['project_path']=str(args.output.resolve())
    except Exception as error:
        receipt['error']=str(error)[:4096]
    finally:
        try:
            post={str(p):hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}
            receipt['source_postcheck']=post==receipt['source_hashes']
        except OSError as error:
            receipt['source_postcheck']=False
            receipt['postcheck_error']=str(error)[:1024]
        receipt['complete']=receipt['complete'] and receipt['source_postcheck']
        (args.output/'receipt.json').write_text(json.dumps(receipt,indent=2,sort_keys=True)+'\n')
    return 0 if receipt['complete'] else 1

if __name__=='__main__':
    raise SystemExit(main())
