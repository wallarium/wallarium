#!/usr/bin/python3
"""Two literal YUVA420 frames; storage first, then production straight-RGBA proof."""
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
CASES = ('vp9-webm', 'marker-only-no-alpha-payload')
WIDTH = HEIGHT = 64
FRAME_BYTES = WIDTH * HEIGHT * 4
YUVA_BYTES = WIDTH * HEIGHT * 5 // 2
# Preregistered encoded-sRGB BT709 limited-range anchors. No candidate supplies RGB.
YUV = ((16, 128, 128), (235, 128, 128), (126, 84, 184), (128, 128, 128))
RGB = ((0, 0, 0), (255, 255, 255), (228, 108, 35), (130, 130, 130))
ALPHA = (0, 64, 128, 255)
SAR_ALPHA = (64, 0, 128, 255)  # white hidden atA0, colored opaque/partial neighbors
TOLERANCE = 3
# Preregistered lossy VP8 profile: RGB8 vs independent literal, storageYUV<=2,
# storageA<=1/endpoints exact, productionA byte-exact to independent storedA.
VP8_RGB_TOLERANCE = 8
VP8_STORAGE_TOLERANCE = 2
VP8_ALPHA_TOLERANCE = 1


def profile_format(profile, case):
    if profile in ('ffv1-yuva8', 'ffv1-yuva10'):
        if case not in (('yuva420p10le', 'yuva422p10le', 'yuva444p10le') if profile == 'ffv1-yuva10' else ('yuva420p', 'yuva422p', 'yuva444p')):
            raise base.InventoryError('yuva_case')
        return 'ffv1', 'ffv1', case
    if profile == 'vp8':
        return 'vp8', 'libvpx', 'yuva420p'
    if profile in ('vp9','vp9-sar'):
        return 'vp9', 'libvpx-vp9', 'yuva420p'
    raise base.InventoryError('alpha_profile')

SOURCE_FILES = (Path(__file__), Path(color.__file__), Path(color.oracle.__file__),
                Path(decode.__file__), Path(base.__file__), base._RUNNER_PATH)
SOURCE_HASHES = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}


def literal_frame(index, pixel_format="yuva420p", horizontal_alpha=False):
    y = bytes(YUV[(x // 16 + index) % 4][0] for row in range(64) for x in range(64))
    sx = 1 if pixel_format.startswith('yuva444p') else 2
    sy = 2 if pixel_format.startswith('yuva420p') else 1
    uv = [bytes(YUV[(x // (16 // sx) + index) % 4][channel]
                for row in range(64 // sy) for x in range(64 // sx))
          for channel in (1, 2)]
    alpha_values = SAR_ALPHA if horizontal_alpha else ALPHA
    a = bytes(alpha_values[((x if horizontal_alpha else row) // 16 + index) % 4] for row in range(64) for x in range(64))
    if pixel_format.endswith('10le'):
        import struct
        # Color has exact 8-bit code-value scaling; alpha includes non-multiple
        # four midpoints. Independent output target is round(255*A/1023).
        color10 = b''.join(struct.pack('<H', v*4) for v in y + uv[0] + uv[1])
        alpha10 = (0,257,514,1023)
        return color10 + b''.join(struct.pack('<H',alpha10[(row//16+index)%4])
                                  for row in range(64) for x in range(64))
    return y + uv[0] + uv[1] + a


def expected_rgba(index):
    return bytes(value for row in range(64) for x in range(64)
                 for value in (*RGB[(x // 16 + index) % 4], ALPHA[(row // 16 + index) % 4]))


def expected_sar_rgba(index):
    """Independent encoded-RGB premultiplied triangle, source64→display128.

    Integer quarter weights avoid float edge drift. Clamp each source index;
    no candidate decode/conversion supplies any expected component.
    """
    result=bytearray()
    for row in range(64):
        for x in range(128):
            q=2*x-1  # sourcecenter=(2*x-1)/4
            left=q//4
            fraction=q-4*left
            samples=[(max(0,min(63,left)),4-fraction),(max(0,min(63,left+1)),fraction)]
            alpha=sum(weight*SAR_ALPHA[(source//16+index)%4] for source,weight in samples)
            rgb=[0,0,0] if alpha==0 else [
                (2*sum(weight*SAR_ALPHA[(source//16+index)%4]*RGB[(source//16+index)%4][c]
                       for source,weight in samples)+alpha)//(2*alpha) for c in range(3)]
            result.extend((*rgb,(alpha+2)//4))
    return bytes(result)


def black_matte(index, sar=False):
    rgba = expected_sar_rgba(index) if sar else expected_rgba(index)
    return bytes(value for offset in range(0, len(rgba), 4)
                 for value in (*((rgba[offset + channel] * rgba[offset + 3] + 127) // 255
                                  for channel in range(3)), 255))


def check_pixels(data, index, profile="vp9", alpha_reference=None):
    expected = expected_sar_rgba(index) if profile=='vp9-sar' else expected_rgba(index)
    frame_bytes = 32768 if profile=='vp9-sar' else FRAME_BYTES
    if len(data) != frame_bytes:
        raise base.InventoryError('vp9_alpha_rgba_extent')
    maximum = 0
    for offset in range(0, frame_bytes, 4):
        expected_alpha = (alpha_reference[index * 4096 + offset // 4]
                          if profile == 'vp8' and alpha_reference is not None else expected[offset + 3])
        if abs(data[offset + 3] - expected_alpha) > (1 if profile in ('ffv1-yuva10','vp9-sar') else 0) or (expected_alpha in (0,255) and data[offset + 3] != expected_alpha):
            raise base.InventoryError('vp9_alpha_exact_alpha')
        error = max(abs(data[offset + channel] - expected[offset + channel]) for channel in range(3))
        maximum = max(maximum, error)
        if error > (VP8_RGB_TOLERANCE if profile == "vp8" else 6 if profile=="vp9-sar" else TOLERANCE):
            raise base.InventoryError('vp9_alpha_full_pixel_rgb')
    return {'rgb_max_error': maximum, 'rgb_pixels_checked': frame_bytes//4, 'alpha_pixels_checked': frame_bytes//4}


def validate_header(raw, profile="vp9", case="vp9-webm"):
    streams = raw.get('streams') if isinstance(raw, dict) else None
    if not isinstance(streams, list) or len(streams) != 1 or not isinstance(streams[0], dict):
        raise base.InventoryError('vp9_alpha_header_stream')
    facts = streams[0]
    codec, _, pixel = profile_format(profile, case)
    expected = {'width': 64, 'height': 64, 'codec_name': codec, 'pix_fmt': pixel if profile.startswith('ffv1-yuva') else 'yuv420p',
                'field_order': 'progressive', 'sample_aspect_ratio': '2:1' if profile=='vp9-sar' else '1:1',
                'color_space': 'bt709', 'color_range': 'tv',
                'color_transfer': 'iec61966-2-1', 'color_primaries': 'bt709'}
    if profile == 'ffv1-yuva10':
        expected['bits_per_raw_sample']='10'
    if any(facts.get(key) != value for key, value in expected.items()):
        raise base.InventoryError('vp9_alpha_storage_header:' + json.dumps(facts, sort_keys=True))
    tags = facts.get('tags')
    if profile.startswith("ffv1-yuva"):
        if isinstance(tags,dict) and any(value not in (None,'1') for key,value in tags.items() if key.lower() == 'alpha_mode'):
            raise base.InventoryError('yuva_alpha_marker_invalid')
        return facts
    if not isinstance(tags, dict):
        raise base.InventoryError('vp9_alpha_marker_missing')
    markers = [value for key, value in tags.items() if key.lower() == 'alpha_mode']
    if not markers or any(value != '1' for value in markers):
        raise base.InventoryError('vp9_alpha_marker_invalid')
    return facts


def generate(case, directory, deadline, profile="vp9"):
    marker_only = case == 'marker-only-no-alpha-payload'
    gap = case == 'vp8-gap'
    codec, encoder, source_format = profile_format(profile, case)
    literal = b''.join(literal_frame(index, source_format, profile=='vp9-sar')[:6144] if marker_only else literal_frame(index, source_format, profile=='vp9-sar') for index in range(2))
    pixel_format = 'yuv420p' if marker_only else source_format
    raw = directory / ('literal.' + pixel_format)
    raw.write_bytes(literal)
    encoded = directory / ('alpha.mkv' if profile.startswith('ffv1-yuva') else 'alpha.webm')
    argv = ['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1', '-filter_threads', '1',
        '-f', 'rawvideo', '-pixel_format', pixel_format, '-video_size', '64x64', '-framerate', '10',
        '-i', '/proc/self/fd/0', '-frames:v', '2', '-an', '-sn', '-dn',
        '-vf', 'setsar=1,setparams=field_mode=prog:range=tv:colorspace=bt709:color_trc=iec61966-2-1:color_primaries=bt709',
        '-c:v', encoder, *(['-level', '3'] if profile.startswith('ffv1-yuva') else
        (['-lossless', '1'] if profile in ('vp9','vp9-sar') else ['-qmin', '0', '-qmax', '0', '-b:v', '10000000']) +
        ['-auto-alt-ref', '0', '-lag-in-frames', '0', '-deadline', 'good', '-cpu-used', '0', '-g', '1']),
        '-threads', '1', '-pix_fmt', '+' + pixel_format,
        '-field_order', 'progressive', '-color_range', 'tv', '-colorspace', 'bt709',
        '-color_trc', 'iec61966-2-1', '-color_primaries', 'bt709',
        '-f', 'matroska' if profile.startswith('ffv1-yuva') else 'webm', '-fs', '1048576', str(encoded)]
    if profile=='vp9-sar':
        vf=argv.index('-vf')+1
        argv[vf]=argv[vf].replace('setsar=1,','setsar=2/1,',1)
    if gap:
        vf = argv.index('-vf') + 1
        argv[vf] += r',setpts=if(eq(N\,0)\,0\,23)'
        argv[-1:-1] = ['-fps_mode', 'passthrough']
    if marker_only:
        argv[-1:-1] = ['-metadata:s:v:0', 'alpha_mode=1']
    fd = base.secure_open(raw)
    try:
        _, witness = color.tool(argv, fd, deadline)
    finally:
        os.close(fd)
    if encoded.stat().st_size > 1024**2:
        raise base.InventoryError('vp9_alpha_encoded_cap')
    if not marker_only:
        (directory / 'project.json').write_text(json.dumps({'type':'video','file':encoded.name}) + '\n')
        for index in range(2):
            (directory / f'expected-{index}.rgba').write_bytes(expected_sar_rgba(index) if profile=='vp9-sar' else expected_rgba(index))
            (directory / f'expected-black-matte-{index}.rgba').write_bytes(black_matte(index,profile=='vp9-sar'))
    return encoded, witness


def preflight(case, fd, deadline, profile="vp9"):
    marker_only = case == 'marker-only-no-alpha-payload'
    _, decoder, source_format = profile_format(profile, case)
    pixel_format = 'yuv420p' if marker_only else source_format
    output, witness = color.tool(['/usr/bin/ffprobe', '-v', 'error', '-threads', '1',
        '-max_alloc', '67108864', '-probesize', '8388608', '-analyzeduration', '2000000',
        '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'matroska,webm', '-select_streams', 'v:0',
        '-show_entries', 'stream=width,height,codec_name,pix_fmt,bits_per_raw_sample,field_order,sample_aspect_ratio,color_space,color_range,color_transfer,color_primaries:stream_tags=alpha_mode,ALPHA_MODE',
        '-of', 'json', '-i', '/proc/self/fd/0'], fd, deadline, output_cap=65536)
    facts = validate_header(json.loads(output), profile, case)
    raw, roundtrip = color.tool(['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1',
        '-noautorotate', '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'matroska,webm',
        '-c:v', decoder, '-i', '/proc/self/fd/0', '-map', '0:v:0', '-an', '-sn', '-dn',
        '-c:v', 'rawvideo', '-pix_fmt', pixel_format, '-threads', '1', '-fps_mode', 'passthrough',
        '-f', 'rawvideo', 'pipe:1'], fd, deadline, output_cap=2 * len(literal_frame(0, source_format)) + 1)
    expected = b''.join(literal_frame(index, source_format, profile=='vp9-sar')[:6144] if marker_only else literal_frame(index, source_format, profile=='vp9-sar') for index in range(2))
    timing = None
    if case == 'vp8-gap':
        frame_out, timing_witness = color.tool(['/usr/bin/ffprobe','-v','error','-threads','1',
            '-max_alloc','67108864','-probesize','8388608','-analyzeduration','2000000',
            '-protocol_whitelist','file,pipe','-format_whitelist','matroska,webm',
            '-select_streams','v:0','-show_frames','-show_entries','frame=pts_time,duration_time',
            '-of','json','-i','/proc/self/fd/0'],fd,deadline,output_cap=65536)
        timing = json.loads(frame_out)
        wanted = [{'pts_time':'0.000000','duration_time':'0.100000'},
                  {'pts_time':'2.300000','duration_time':'0.100000'}]
        if timing.get('frames') != wanted:
            raise base.InventoryError('vp8_gap_storage_timing:' + json.dumps(timing,sort_keys=True))
        timing = dict(frames=timing['frames'],supervision=timing_witness)
    alpha_reference = b''
    if profile == 'vp8':
        size = 6144 if marker_only else 10240
        if len(raw) != len(expected):
            raise base.InventoryError('vp8_storage_extent')
        for i, (actual, authored) in enumerate(zip(raw, expected)):
            alpha = not marker_only and i % size >= 6144
            if abs(actual - authored) > (VP8_ALPHA_TOLERANCE if alpha else VP8_STORAGE_TOLERANCE):
                raise base.InventoryError('vp8_lossy_storage_bound')
            if alpha and authored in (0, 255) and actual != authored:
                raise base.InventoryError('vp8_storage_alpha_endpoints')
        if not marker_only:
            alpha_reference = raw[6144:10240] + raw[16384:20480]
    elif raw != expected:
        raise base.InventoryError('vp9_alpha_literal_yuva_storage_roundtrip')
    return dict(facts=facts, header_supervision=witness, roundtrip_supervision=roundtrip,
                stored_alpha_reference_hex=alpha_reference.hex(), timing=timing,
                storage_predicate='lossyYUV2/A1/endpoints_exact' if profile == 'vp8' else 'byte_exact_literal',
                literal_yuva_sha256=hashlib.sha256(raw).hexdigest(),
                limitation='Storage oracle only; production RGBA checked separately')


def verify(payload, directory, profile="vp9", case="vp9-webm", alpha_reference=None):
    if not isinstance(payload, dict):
        raise base.InventoryError('vp9_alpha_helper_protocol')
    stop = payload.get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
        raise base.RetirementError('vp9_alpha_stop_unconfirmed')
    if payload.get('decode') != 'ok' or 'error' not in payload or payload['error'] is not None:
        if isinstance(payload.get('error'), dict) and payload['error'].get('kind') == 'cleanup':
            raise base.RetirementError('vp9_alpha_decoder_cleanup')
        raise base.InventoryError('vp9_alpha_decode_failed')
    if profile == 'vp8' and (not isinstance(alpha_reference, bytes) or len(alpha_reference) != 8192):
        raise base.InventoryError('vp8_independent_stored_alpha_missing')
    info = payload.get('info', {})
    if any(info.get(key) != value for key, value in {'alpha':'Straight','width':128 if profile=='vp9-sar' else 64,'height':64,'codec':profile_format(profile, case)[0],'color_assumptions':[]}.items()):
        raise base.InventoryError('vp9_alpha_info_contract')
    stages = payload.get('stages')
    if not isinstance(stages, list) or len(stages) != 3:
        raise base.InventoryError('vp9_alpha_stage_count')
    artifacts = []
    for stage, fact in enumerate(stages):
        count = 1 if stage == 2 else 2
        if fact.get('stage') != stage or fact.get('eof') is not True or fact.get('children_after_eof') != []:
            raise base.RetirementError('vp9_alpha_eof_restart_unconfirmed')
        records = fact.get('frames')
        cycle = (2_400_000_000 if case == 'vp8-gap' and stage != 2 else count*100_000_000)
        if not isinstance(records, list) or len(records) != count or fact.get('cycle_duration_ns') != cycle:
            raise base.InventoryError('vp9_alpha_exact_count_cycle')
        for index, frame in enumerate(records):
            source_index = 1 if stage == 2 else index
            name = f'stage-{stage}-frame-{index}.rgba'
            step = 2_300_000_000 if case == 'vp8-gap' else 100_000_000
            expected = {'file':name,'alpha':'Straight','source_pts_ns':source_index * step,
                        'pts_ns':index * step,'duration_ns':100_000_000,
                        'width':128 if profile=='vp9-sar' else 64,'height':64,
                        'stride':512 if profile=='vp9-sar' else 256,'bytes':32768 if profile=='vp9-sar' else FRAME_BYTES}
            if frame != expected:
                raise base.InventoryError('vp9_alpha_exact_pts_shape')
            fd = base.secure_open(directory / name)
            try:
                data = os.pread(fd, (32768 if profile=='vp9-sar' else FRAME_BYTES) + 1, 0)
            finally:
                os.close(fd)
            checked = check_pixels(data, source_index, profile, alpha_reference)
            artifacts.append(dict(file=name, sha256=hashlib.sha256(data).hexdigest(), bytes=len(data), **checked))
    if profile=='vp9-sar' and not (artifacts[0]['sha256']==artifacts[2]['sha256']
            and artifacts[1]['sha256']==artifacts[3]['sha256']==artifacts[4]['sha256']):
        raise base.InventoryError('vp9_sar_restart_seek_pixels_changed')
    if {path.name for path in directory.iterdir()} != {item['file'] for item in artifacts}:
        raise base.InventoryError('vp9_alpha_unexpected_artifact')
    return artifacts


def candidate(fd, decoder_fd, directory, deadline, *, marker_only=False, profile="vp9", case="vp9-webm", alpha_reference=None):
    directory.mkdir()
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    mode = 'vp9-alpha-sar-fixture' if profile=='vp9-sar' else 'vp8-alpha-gap-fixture' if case == 'vp8-gap' else 'vp9-alpha-fixture'
    code, out, err = base.run_owned([f'/proc/self/fd/{decoder_fd}', str(directory), '2', '8000', '163840' if profile=='vp9-sar' else '81920', mode],
        fd, deadline, (decoder_fd,), case_timeout=10, witness=witness,
        rss_limit=decode.RSS_LIMIT, require_clean_exit=True)
    (directory.parent / 'helper.json').write_bytes(out)
    (directory.parent / 'helper.stderr').write_bytes(err)
    payload = json.loads(out)
    if not isinstance(payload, dict):
        raise base.InventoryError('vp9_alpha_helper_protocol')
    if marker_only:
        stop = payload.get('stop', {})
        if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
            raise base.RetirementError('vp9_alpha_marker_only_cleanup')
        error = payload.get('error')
        if isinstance(error, dict) and error.get('kind') == 'cleanup':
            raise base.RetirementError('vp9_alpha_marker_only_cleanup')
        failure = payload.get('vp9_alpha_failure')
        expected_backend = (isinstance(failure, dict) and set(failure) == {'backend', 'exit_code'}
                            and failure.get('backend') == 'ffmpeg'
                            and type(failure.get('exit_code')) is int and failure['exit_code'] == 234)
        # The helper successfully delivers failed-decode JSON with process exit0.
        # Only pinned FFmpeg EINVAL/-22 -> POSIX exit234 is the expected semantic extraction rejection.
        if (code != 0 or payload.get('decode') != 'failed' or not isinstance(error, dict)
                or error.get('kind') != 'backend' or not expected_backend
                or payload.get('stages') != [] or list(directory.iterdir())):
            raise base.InventoryError('vp9_alpha_marker_only_must_fail_without_output')
        return dict(expected_rejection=True, profile=payload, supervision=witness,
                    stderr=err.decode('utf-8', errors='replace'))
    artifacts = verify(payload, directory, profile, case, alpha_reference)
    if code != 0:
        raise base.InventoryError('vp9_alpha_helper_exit')
    return dict(profile=json.loads(out), artifacts=artifacts, supervision=witness,
                stderr=err.decode('utf-8', errors='replace'))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--profile', choices=('vp9', 'vp9-sar', 'vp8', 'ffv1-yuva8', 'ffv1-yuva10'), default='vp9')
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--preflight-only', action='store_true')
    parser.add_argument('--timeout', type=float, default=60)
    args = parser.parse_args()
    if not 0 < args.timeout <= 60:
        parser.error('alpha timeout cap60s')
    cases = (('yuva420p10le','yuva422p10le','yuva444p10le') if args.profile == 'ffv1-yuva10' else
             ('yuva420p', 'yuva422p', 'yuva444p') if args.profile == 'ffv1-yuva8' else
             ('vp8-webm','vp8-gap','marker-only-no-alpha-payload') if args.profile == 'vp8' else CASES)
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
                        raise base.InventoryError('alpha_tool_version_failed')
                    tools[name].update(version=version.decode('utf-8', errors='replace'),
                                       stderr=diagnostics.decode('utf-8', errors='replace'))
            finally:
                os.close(fd)
        if base.hash_fd(decoder_fd, deadline, budget) != (tools['decoder']['sha256'], tuple(tools['decoder']['identity'])):
            raise base.InventoryError('alpha_retained_decoder_changed')
    except (OSError, ValueError, base.InventoryError) as error:
        setup_error = str(error)
        if isinstance(error, base.RetirementError):
            base.terminal(str(error))
    halt = setup_error
    try:
        for case in cases:
            result = {'id': case, 'status': 'NOT_RUN'}
            if not halt and not base.CANCELLED and base.TERMINAL_REASON is None:
                fd = None
                try:
                    directory = output / case
                    directory.mkdir()
                    media, generation = generate(case, directory, deadline, args.profile)
                    fd = base.secure_open(media)
                    binding = base.hash_fd(fd, deadline, budget)
                    result.update(generation=generation, media_sha256=binding[0], preflight=preflight(case, fd, deadline, args.profile))
                    if not args.preflight_only:
                        result['decode'] = candidate(fd, decoder_fd, directory / 'decoded', deadline, marker_only=case == 'marker-only-no-alpha-payload', profile=args.profile, case=case,
                            alpha_reference=bytes.fromhex(result['preflight']['stored_alpha_reference_hex']) or None)
                    if base.hash_fd(fd, deadline, budget) != binding:
                        raise base.InventoryError('alpha_retained_media_changed')
                    rebound = base.secure_open(media)
                    try:
                        if base.hash_fd(rebound, deadline, budget) != binding:
                            raise base.InventoryError('alpha_media_binding_changed')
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
        receipt = {'scope': f'{args.profile}_LITERAL_STORAGE_ONLY' if args.preflight_only else f'{args.profile}_ACTUAL_STRAIGHT_RGBA_CPU_EOF_RESTART_SEEK',
                   'profile':args.profile,'denominator': len(cases), 'results': results, 'tools': tools, 'tools_postchecks': post,
                   'setup_error': setup_error, 'halt_reason': halt, 'terminal_retirement_fault': base.TERMINAL_REASON,
                   'source_hashes': SOURCE_HASHES, 'sources_unchanged': unchanged,
                   'pixel_tolerance': VP8_RGB_TOLERANCE if args.profile == 'vp8' else 6 if args.profile=='vp9-sar' else TOLERANCE, 'alpha_tolerance': 1 if args.profile in ('ffv1-yuva10','vp9-sar') else 0,
                   'alpha_reference': 'independent_stored_libvpx_A' if args.profile == 'vp8' else 'literal', 'expected_bytes': 'authored literal, not FFmpeg output',
                   'complete': setup_error is None and unchanged and not base.CANCELLED and base.TERMINAL_REASON is None
                   and all(post.get(k) is True for k in ('decoder', 'ffmpeg', 'ffprobe'))
                   and len(results) == len(cases) and all(r['status'] == 'VERIFIED' for r in results)}
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)


if __name__ == '__main__':
    raise SystemExit(main())
