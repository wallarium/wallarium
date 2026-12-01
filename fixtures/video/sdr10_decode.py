#!/usr/bin/env python3
"""Progressive planar10 SDR: literal planes and independent RGBA8 interior oracle."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import time

import color_inventory as color
import decode_inventory as decode

base = decode.base
DEPTH = 10
RGB_FORMAT = None
SEMIPLANAR = None
WIDTH, HEIGHT, FRAME_BYTES = 64, 32, 8192
MARGIN, TOLERANCE = 4, 3
CASES = {f'{sub}-{range_}': (f'yuv{sub}p10le', range_, 'bt709')
         for sub in ('420', '422', '444') for range_ in ('tv', 'pc')}
CASES['444-601-tv'] = ('yuv444p10le', 'tv', 'smpte170m')
LOCKED_RGB = {('tv','bt709'): ((0,0,0),(255,255,255),(128,128,128),(230,107,36)),
              ('pc','bt709'): ((0,0,0),(255,255,255),(126,126,126),(215,108,45)),
              ('tv','smpte170m'): ((0,0,0),(255,255,255),(140,140,140),(218,116,55))}
SOURCE_FILES = (Path(__file__), Path(color.__file__), Path(color.oracle.__file__),
                Path(decode.__file__), Path(base.__file__), base._RUNNER_PATH)
SOURCE_HASHES = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}


def patches(case, frame):
    _, range_, _ = CASES[case]
    values = (((0 if range_ == 'pc' else 256,2048,2048),
               (4095 if range_ == 'pc' else 3760,2048,2048),(2021,2048,2048),(2021,1349,2957))
              if DEPTH == 12 else ((0 if range_ == 'pc' else 64,512,512),
              (1023 if range_ == 'pc' else 940,512,512),(505,512,512),(505,337,739)))
    return values[frame:] + values[:frame]


def literal_frame(case, frame):
    import struct
    format_, _, _ = CASES[case]
    if RGB_FORMAT:
        maximum=(1 << DEPTH)-1
        colored={10:(901,257,129),12:(3607,1031,519),16:(57825,16449,8225)}[DEPTH]
        values=((0,0,0),(maximum,maximum,maximum),colored,(maximum,0,maximum))
        values=values[frame:]+values[:frame]
        if format_.startswith('gbrp'):
            return b''.join(struct.pack('<H',values[x//16][c])
                            for c in (1,2,0) for y in range(HEIGHT) for x in range(WIDTH))
        channels=(2,1,0) if format_=='bgr48le' else (0,1,2)
        return b''.join(struct.pack('<H',values[x//16][c])
                        for y in range(HEIGHT) for x in range(WIDTH) for c in channels)
    sx = 1 if format_.startswith('yuv444p') else 2
    sy = 2 if format_.startswith('yuv420p') else 1
    values = patches(case, frame)
    if SEMIPLANAR:
        shift=16-DEPTH
        y=b''.join(struct.pack('<H',values[x//16][0] << shift)
                   for row in range(HEIGHT) for x in range(WIDTH))
        uv=b''.join(struct.pack('<H',values[x//8][c] << shift)
                    for row in range(HEIGHT//2) for x in range(WIDTH//2) for c in (1,2))
        return y+uv
    data = bytearray()
    for component in range(3):
        w,h = (WIDTH,HEIGHT) if component == 0 else (WIDTH//sx,HEIGHT//sy)
        for _ in range(h):
            for x in range(w):
                data.extend(struct.pack('<H', values[x//(w//4)][component]))
    return bytes(data)


def expected_rgb10(pixel, range_, standard):
    y,u,v = pixel
    full = range_ == 'pc'
    y = y/1023 if full else (y-64)/876
    u,v = (u-512)/(1023 if full else 896),(v-512)/(1023 if full else 896)
    kr,kb = (.299,.114) if standard == 'smpte170m' else (.2126,.0722)
    kg = 1-kr-kb
    encoded = (y+2*(1-kr)*v,y-2*kb*(1-kb)*u/kg-2*kr*(1-kr)*v/kg,y+2*(1-kb)*u)
    if standard == 'smpte170m':
        linear = tuple(color.oracle.inverse(value, standard) for value in encoded)
        linear = tuple(sum(a*b for a,b in zip(row,linear)) for row in color.oracle.SMPTE_C_TO_709)
        encoded = tuple(12.92*v if v <= .0031308 else 1.055*v**(1/2.4)-.055 for v in linear)
    return tuple(color.oracle.quantize(v) for v in encoded)


def validate_header(case, raw):
    streams = raw.get('streams') if isinstance(raw,dict) else None
    if not isinstance(streams,list) or len(streams)!=1 or not isinstance(streams[0],dict):
        raise base.InventoryError('sdr10_header_stream')
    facts=streams[0]
    format_,range_,standard=CASES[case]
    expected={'width':WIDTH,'height':HEIGHT,'codec_name':'ffv1','pix_fmt':format_,
              'bits_per_raw_sample':str(DEPTH),'field_order':'progressive','color_range':range_,
              'color_space':standard,'color_transfer':standard if standard=='smpte170m' else 'iec61966-2-1',
              'color_primaries':standard,'r_frame_rate':'10/1'}
    if RGB_FORMAT:
        expected['color_primaries']='bt709'
        expected.update(codec_name='tiff' if RGB_FORMAT=='rgb48le' else 'rawvideo' if RGB_FORMAT=='bgr48le' else 'ffv1')
        if expected['codec_name'] in ('rawvideo','tiff'):
            expected.pop('bits_per_raw_sample')
        if RGB_FORMAT=='rgb48le':
            # MOV nclc does not carry range; this exact TIFF profile exercises
            # the existing RGB missing-range -> full policy, not a retag.
            expected['color_range']=None
    if SEMIPLANAR:
        expected['codec_name']='rawvideo'
        expected.pop('bits_per_raw_sample')
    if any(facts.get(key)!=value for key,value in expected.items()):
        raise base.InventoryError('sdr10_storage_header:'+json.dumps(facts,sort_keys=True))
    return facts


def check_pixels(data, case, frame):
    if len(data)!=FRAME_BYTES or any(a!=255 for a in data[3::4]):
        raise base.InventoryError('sdr10_full_shape_alpha')
    _,range_,standard=CASES[case]
    if RGB_FORMAT:
        expected=((0,0,0),(255,255,255),(225,64,32),(255,0,255))
        expected=expected[frame:]+expected[:frame]
        worst=0
        for y in range(HEIGHT):
            for x in range(WIDTH):
                at=(y*WIDTH+x)*4
                target=expected[x//16]
                error=max(abs(data[at+c]-target[c]) for c in range(3))
                if error>1 or any(target[c] in (0,255) and data[at+c]!=target[c] for c in range(3)):
                    raise base.InventoryError('rgb_high_depth_numeric_or_endpoint')
                worst=max(worst,error)
        return {'rgb_pixels_checked':WIDTH*HEIGHT,'rgb_max_error':worst,'full_shape_alpha_pixels':WIDTH*HEIGHT}
    expected=LOCKED_RGB[(range_,standard)]
    expected=expected[frame:]+expected[:frame]
    count=worst=0
    for y in range(MARGIN,HEIGHT-MARGIN):
        for patch in range(4):
            for x in range(patch*16+MARGIN,(patch+1)*16-MARGIN):
                at=(y*WIDTH+x)*4
                error=max(abs(data[at+c]-expected[patch][c]) for c in range(3))
                worst=max(worst,error)
                if error>TOLERANCE:
                    raise base.InventoryError(f'sdr10_numeric:frame{frame}:x{x}:y{y}:error{error}')
                count+=1
    if count!=768:
        raise base.InventoryError('sdr10_checked_pixel_contract')
    return {'checked_rgb_interior_pixels':count,'full_shape_alpha_pixels':WIDTH*HEIGHT,
            'max_error':worst,'margin':MARGIN,'tolerance':TOLERANCE}


def generate(case, directory, deadline):
    format_,range_,standard=CASES[case]
    literal=literal_frame(case,0)+literal_frame(case,1)
    raw=directory/'literal.yuv10le'
    raw.write_bytes(literal)
    encoded=directory/('sdr-rgb.mov' if RGB_FORMAT=='rgb48le' else 'sdr-bgr.avi' if RGB_FORMAT=='bgr48le' else 'sdr10.mkv')
    transfer=standard if standard=='smpte170m' else 'iec61966-2-1'
    argv=['/usr/bin/ffmpeg','-nostdin','-v','error','-threads','1','-filter_threads','1',
          '-f','rawvideo','-pixel_format',format_,'-video_size','64x32','-framerate','10',
          '-i','/proc/self/fd/0','-frames:v','2','-an','-sn','-dn','-c:v','ffv1','-level','3',
          '-threads','1','-pix_fmt','+'+format_,'-field_order','progressive',
          '-vf',f'setparams=field_mode=prog:range={range_}:colorspace={standard}:color_trc={transfer}:color_primaries={standard}',
          '-color_range',range_,'-colorspace',standard,'-color_trc',transfer,'-color_primaries',standard,
          '-f','matroska','-fs','1048576',str(encoded)]
    if RGB_FORMAT:
        # RGB matrix AVOption token is rgb, while setparams/header uses gbr.
        argv[argv.index('-colorspace')+1]='rgb'
        if RGB_FORMAT in ('rgb48le','bgr48le'):
            at=argv.index('-c:v')
            argv[at+1]='tiff' if RGB_FORMAT=='rgb48le' else 'rawvideo'
            at=argv.index('-level'); del argv[at:at+2]
            if RGB_FORMAT=='rgb48le':
                argv[argv.index('-f',argv.index('-vf'))+1]='mov'
            else:
                argv[argv.index('-f',argv.index('-vf'))+1]='avi'
                argv[-1:-1]=['-vtag','BGR0']
    if SEMIPLANAR:
        at=argv.index('-c:v'); argv[at+1]='rawvideo'
        at=argv.index('-level'); del argv[at:at+2]
        argv[-1:-1]=['-allow_raw_vfw','1']
    if RGB_FORMAT:
        vf=argv.index('-vf')+1
        argv[vf]=argv[vf].replace('color_primaries=gbr','color_primaries=bt709')
        argv[argv.index('-color_primaries')+1]='bt709'
    fd=base.secure_open(raw)
    try:
        _,witness=color.tool(argv,fd,deadline)
    finally:
        os.close(fd)
    if encoded.stat().st_size>1024**2:
        raise base.InventoryError('sdr10_encoded_cap')
    return encoded,witness


def preflight(case, fd, deadline):
    output,witness=color.tool(['/usr/bin/ffprobe','-v','error','-threads','1','-max_alloc','67108864',
        '-probesize','8388608','-analyzeduration','2000000','-protocol_whitelist','file,pipe',
        '-format_whitelist','mov,matroska,avi','-select_streams','v:0','-show_entries',
        'stream=width,height,codec_name,pix_fmt,bits_per_raw_sample,field_order,color_space,color_range,color_transfer,color_primaries,r_frame_rate',
        '-of','json','-i','/proc/self/fd/0'],fd,deadline,output_cap=65536)
    facts=validate_header(case,json.loads(output))
    raw,roundtrip=color.tool(['/usr/bin/ffmpeg','-nostdin','-v','error','-threads','1','-noautorotate',
        '-protocol_whitelist','file,pipe','-format_whitelist','mov,matroska,avi','-i','/proc/self/fd/0',
        '-map','0:v:0','-an','-sn','-dn','-c:v','rawvideo','-pix_fmt',CASES[case][0],'-threads','1',
        '-fps_mode','passthrough','-f','rawvideo','pipe:1'],fd,deadline,output_cap=max(24577,2*len(literal_frame(case,0))+1))
    if raw!=literal_frame(case,0)+literal_frame(case,1):
        raise base.InventoryError('sdr10_literal_storage_roundtrip')
    return {'facts':facts,'header_supervision':witness,'roundtrip_supervision':roundtrip,
            'literal_sha256':hashlib.sha256(raw).hexdigest(),'literal_bytes':len(raw)}


def verify(payload, directory, case):
    if not isinstance(payload, dict):
        raise base.InventoryError('sdr10_helper_protocol')
    stop = payload.get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
        raise base.RetirementError('sdr10_stop_unconfirmed')
    if payload.get('decode') != 'ok' or 'error' not in payload or payload['error'] is not None:
        if isinstance(payload.get('error'), dict) and payload['error'].get('kind') == 'cleanup':
            raise base.RetirementError('sdr10_decoder_cleanup')
        raise base.InventoryError('sdr10_decode_failed')
    info = payload.get('info', {})
    if info.get('alpha') != 'Opaque' or info.get('width') != WIDTH or info.get('height') != HEIGHT:
        raise base.InventoryError('sdr10_info_contract')
    stages = payload.get('stages')
    if not isinstance(stages, list) or len(stages) != 3:
        raise base.InventoryError('sdr10_stage_count')
    artifacts = []
    for stage, fact in enumerate(stages):
        count = 1 if stage == 2 else 2
        if fact.get('stage') != stage or fact.get('eof') is not True or fact.get('children_after_eof') != []:
            raise base.RetirementError('sdr10_eof_restart_unconfirmed')
        records = fact.get('frames')
        if not isinstance(records, list) or len(records) != count:
            raise base.InventoryError('sdr10_exact_count')
        if fact.get('cycle_duration_ns') != count * 100_000_000:
            raise base.InventoryError('sdr10_actual_cycle')
        for i, frame in enumerate(records):
            source_index = 1 if stage == 2 else i
            name = f'stage-{stage}-frame-{i}.rgba'
            expected = {'file': name, 'alpha': 'Opaque', 'source_pts_ns': source_index * 100_000_000,
                        'pts_ns': i * 100_000_000, 'duration_ns': 100_000_000,
                        'width': WIDTH, 'height': HEIGHT, 'stride': 256, 'bytes': FRAME_BYTES}
            if frame != expected:
                raise base.InventoryError('sdr10_exact_pts_shape_mode')
            fd = base.secure_open(directory / name)
            try:
                data = os.pread(fd, FRAME_BYTES + 1, 0)
            finally:
                os.close(fd)
            numeric = check_pixels(data,case,source_index)
            artifacts.append({'file': name, 'sha256': hashlib.sha256(data).hexdigest(), 'bytes': len(data), 'numeric':numeric})
    if not (artifacts[0]['sha256'] == artifacts[2]['sha256']
            and artifacts[1]['sha256'] == artifacts[3]['sha256'] == artifacts[4]['sha256']):
        raise base.InventoryError('sdr10_restart_seek_pixels_changed')
    if {p.name for p in directory.iterdir()} != {a['file'] for a in artifacts}:
        raise base.InventoryError('sdr10_unexpected_artifact')
    return artifacts


def candidate(case, fd, decoder_fd, directory, deadline):
    directory.mkdir()
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    code, out, err = base.run_owned([f'/proc/self/fd/{decoder_fd}', str(directory), '2', '8000', '40960', 'sdr10-fixture'],
        fd, deadline, (decoder_fd,), case_timeout=10, witness=witness, rss_limit=decode.RSS_LIMIT, require_clean_exit=True)
    # Bounded forensic helper output survives a failed validation as well.
    (directory.parent / 'helper.json').write_bytes(out)
    (directory.parent / 'helper.stderr').write_bytes(err)
    payload = json.loads(out)
    # Cleanup errors are classified before process/status errors.
    artifacts = verify(payload, directory, case)
    if code != 0:
        raise base.InventoryError('sdr10_helper_exit')
    return {'profile': payload, 'artifacts': artifacts, 'supervision': witness,
            'stderr': err.decode('utf-8', errors='replace')}


def main():
    global DEPTH, CASES, RGB_FORMAT, SEMIPLANAR
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--depth', choices=(10,12), type=int, default=10)
    parser.add_argument('--semiplanar', choices=('p010le','p012le'))
    parser.add_argument('--rgb-format', choices=('gbrp10le','gbrp12le','gbrp16le','rgb48le','bgr48le'))
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--preflight-only', action='store_true')
    parser.add_argument('--timeout', type=float, default=120)
    args = parser.parse_args()
    if not 0 < args.timeout <= 120:
        parser.error('sdr10 timeout cap120s')
    DEPTH = args.depth
    CASES = {f'{sub}-{range_}': (f'yuv{sub}p{DEPTH}le', range_, 'bt709')
             for sub in ('420','422','444') for range_ in ('tv','pc')}
    if DEPTH == 10:
        CASES['444-601-tv'] = ('yuv444p10le','tv','smpte170m')
    if args.rgb_format and args.semiplanar:
        parser.error('one exact native format profile only')
    RGB_FORMAT=args.rgb_format
    SEMIPLANAR=args.semiplanar
    if RGB_FORMAT:
        DEPTH={'gbrp10le':10,'gbrp12le':12,'gbrp16le':16,'rgb48le':16,'bgr48le':16}[RGB_FORMAT]
        CASES={RGB_FORMAT:(RGB_FORMAT,'pc','gbr')}
    if SEMIPLANAR:
        DEPTH=10 if SEMIPLANAR=='p010le' else 12
        CASES={SEMIPLANAR:(SEMIPLANAR,'tv','bt709')}
    deadline = time.monotonic() + args.timeout
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, base.cancelled)
    output = Path(args.output).absolute()
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    decoder_fd = None
    tools, results = {}, []
    setup_error = None
    budget = [512 * 1024**2]
    try:
        decoder_fd = base.secure_open(args.decoder)
        for name, path in [('decoder', args.decoder), ('ffmpeg', '/usr/bin/ffmpeg'), ('ffprobe', '/usr/bin/ffprobe')]:
            fd = base.secure_open(path)
            try:
                digest, identity = base.hash_fd(fd, deadline, budget)
                tools[name] = {'path': str(path), 'sha256': digest, 'identity': identity}
                if name != 'decoder':
                    with open('/dev/null', 'rb') as empty:
                        code, version, diagnostics = base.run_owned([f'/proc/self/fd/{fd}', '-version'],
                            empty, deadline, (fd,), require_clean_exit=True)
                    if code != 0:
                        raise base.InventoryError('sdr10_tool_version_failed')
                    tools[name].update(version=version.decode('utf-8', errors='replace'),
                                       stderr=diagnostics.decode('utf-8', errors='replace'))
            finally:
                os.close(fd)
        if base.hash_fd(decoder_fd, deadline, budget) != (tools['decoder']['sha256'], tuple(tools['decoder']['identity'])):
            raise base.InventoryError('sdr10_retained_decoder_changed')
    except (OSError, ValueError, base.InventoryError) as error:
        setup_error = str(error)
        if isinstance(error, base.RetirementError):
            base.terminal(str(error))
    halt = setup_error
    try:
        for case in CASES:
            result = {'id': case, 'status': 'NOT_RUN'}
            if not halt and not base.CANCELLED and base.TERMINAL_REASON is None:
                fd = None
                try:
                    directory = output / case
                    directory.mkdir()
                    media, generation = generate(case, directory, deadline)
                    fd = base.secure_open(media)
                    binding = base.hash_fd(fd, deadline, budget)
                    result.update(generation=generation, media_sha256=binding[0], preflight=preflight(case, fd, deadline))
                    if not args.preflight_only:
                        result['decode'] = candidate(case, fd, decoder_fd, directory / 'decoded', deadline)
                    if base.hash_fd(fd, deadline, budget) != binding:
                        raise base.InventoryError('sdr10_retained_media_changed')
                    rebound = base.secure_open(media)
                    try:
                        if base.hash_fd(rebound, deadline, budget) != binding:
                            raise base.InventoryError('sdr10_media_binding_changed')
                    finally:
                        os.close(rebound)
                    result['status'] = 'VERIFIED'
                except (OSError, ValueError, TypeError, KeyError, base.InventoryError) as error:
                    result.update(status='FAILED', reason=str(error))
                    halt = str(error)
                    if isinstance(error, base.RetirementError):
                        base.terminal(str(error))
                finally:
                    if fd is not None:
                        os.close(fd)
            if result['status'] == 'NOT_RUN':
                result['reason'] = halt or base.TERMINAL_REASON or 'cancelled'
            results.append(result)
            (output / f'{case}.json').write_text(json.dumps(result, indent=2) + '\n')
        post = {}
        for name, tool in tools.items():
            try:
                fd = base.secure_open(tool['path'])
                try:
                    post[name] = base.hash_fd(fd, deadline, budget) == (tool['sha256'], tuple(tool['identity']))
                finally:
                    os.close(fd)
            except (OSError, base.InventoryError) as error:
                post[name] = str(error)
        try:
            unchanged = all(hashlib.sha256(p.read_bytes()).hexdigest() == SOURCE_HASHES[str(p)] for p in SOURCE_FILES)
        except OSError:
            unchanged = False
        receipt = {'scope': ('RGB_HIGH_DEPTH_STORAGE_ONLY' if args.preflight_only else 'ACTUAL_RGB_HIGH_DEPTH_FULLPIXELS_EOF_RESTART_SEEK') if RGB_FORMAT else (f'SDR{DEPTH}_STORAGE_ONLY' if args.preflight_only else f'ACTUAL_PROGRESSIVE_SDR{DEPTH}_RGBA8_INTERIOR_EOF_RESTART_SEEK'),
                   'depth':DEPTH,'rgb_format':RGB_FORMAT,'semiplanar':SEMIPLANAR,'denominator': len(CASES), 'results': results, 'tools': tools, 'tools_postchecks': post,
                   'setup_error': setup_error, 'halt_reason': halt, 'terminal_retirement_fault': base.TERMINAL_REASON,
                   'source_hashes': SOURCE_HASHES, 'sources_unchanged': unchanged,
                   'pixel_tolerance': 1 if RGB_FORMAT else TOLERANCE, 'rgb_margin':0 if RGB_FORMAT else MARGIN, 'checked_rgb_pixels_per_frame':2048 if RGB_FORMAT else 768, 'expected_reference': ('literal RGB components and fixed full-pixel RGB8 tuples' if RGB_FORMAT else f'literal{DEPTH}bit planes and fixed independent RGB8 tuples; not FFmpeg output'),
                   'low_bits_claim': f'exact stored{DEPTH}bit values, not proof of no early quantization',
                   'complete': setup_error is None and unchanged and not base.CANCELLED and base.TERMINAL_REASON is None
                   and all(post.get(k) is True for k in ('decoder', 'ffmpeg', 'ffprobe'))
                   and len(results) == len(CASES) and all(r['status'] == 'VERIFIED' for r in results)}
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)


if __name__ == '__main__':
    raise SystemExit(main())
