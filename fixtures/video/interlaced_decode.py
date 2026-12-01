#!/usr/bin/env python3
"""VID-02 literal woven-field oracle; no second deinterlacer/pixel reference."""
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
DEPTH = 8
SUBSAMPLING = "444"
PIXEL_FORMAT = "yuv444p"
WIDTH = HEIGHT = 64
FIELDS = 16
STEP_NS = 20_000_000
TOLERANCE = 3
# Case IDs are logical TFF/BFF labels; FFmpeg persists FFV1 as TB/BT.
CASES = ('tt', 'bb', 'progressive')
PERSISTED_ORDER = {'tt': 'tb', 'bb': 'bt', 'progressive': 'progressive'}
SOURCE_FILES = (Path(__file__), Path(color.__file__), Path(color.oracle.__file__), Path(decode.__file__), Path(base.__file__), base._RUNNER_PATH)
SOURCE_HASHES = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}


def woven(order):
    import struct
    result = bytearray()
    for frame in range(8):
        for row in range(HEIGHT):
            field = 2 * frame if order == 'progressive' else 2 * frame + (row % 2 if order == 'tt' else 1 - row % 2)
            value = 32 + 8 * field
            result.extend((struct.pack('<H', value*(1 << (DEPTH-8))+1) if DEPTH > 8 else bytes([value])) * WIDTH)
        sx = 1 if SUBSAMPLING == '444' else 2
        sy = 2 if SUBSAMPLING == '420' else 1
        result.extend((struct.pack('<H',1 << (DEPTH-1)) if DEPTH > 8 else bytes([128])) * (WIDTH//sx * (HEIGHT//sy) * 2))
    return bytes(result)


def generate(order, directory, deadline):
    literal = woven(order)
    raw = directory / 'literal.yuv'
    raw.write_bytes(literal)
    encoded = directory / 'woven.mkv'
    mode = {'tt': 'tff', 'bb': 'bff', 'progressive': 'prog'}[order]
    argv = ['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1', '-filter_threads', '1',
            '-f', 'rawvideo', '-pixel_format', PIXEL_FORMAT, '-video_size', '64x64', '-framerate', '25',
            '-i', '/proc/self/fd/0', '-frames:v', '8', '-an', '-sn', '-dn', '-c:v', 'ffv1', '-level', '3',
            '-threads', '1', '-pix_fmt', '+' + PIXEL_FORMAT, '-field_order', PERSISTED_ORDER[order],
            '-vf', f'setparams=field_mode={mode}:range=pc:colorspace=bt709:color_trc=iec61966-2-1:color_primaries=bt709',
            '-colorspace', 'bt709', '-color_trc', 'iec61966-2-1', '-color_primaries', 'bt709', '-color_range', 'pc',
            '-fs', '1048576', '-y', str(encoded)]
    fd = base.secure_open(raw)
    try:
        _, witness = color.tool(argv, fd, deadline)
    finally:
        os.close(fd)
    if encoded.stat().st_size > 1024**2:
        raise base.InventoryError('interlace_encoded_cap')
    return encoded, literal, witness


def preflight(order, fd, literal, deadline):
    output, witness = color.tool(['/usr/bin/ffprobe', '-v', 'error', '-threads', '1', '-max_alloc', '67108864',
        '-probesize', '8388608', '-analyzeduration', '2000000', '-protocol_whitelist', 'file,pipe',
        '-format_whitelist', 'matroska', '-select_streams', 'v:0', '-show_entries',
        'stream=width,height,codec_name,bits_per_raw_sample,pix_fmt,field_order,color_space,color_range,color_transfer,color_primaries,r_frame_rate,time_base',
        '-of', 'json', '-i', '/proc/self/fd/0'], fd, deadline, output_cap=65536)
    raw = json.loads(output)
    streams = raw.get('streams')
    if not isinstance(streams, list) or len(streams) != 1:
        raise base.InventoryError('interlace_header_stream')
    facts = streams[0]
    expected = {'width': 64, 'height': 64, 'pix_fmt': PIXEL_FORMAT, 'field_order': PERSISTED_ORDER[order],
                'color_space': 'bt709', 'color_range': 'pc', 'color_transfer': 'iec61966-2-1',
                'color_primaries': 'bt709', 'r_frame_rate': '25/1'}
    if DEPTH > 8:
        expected.update(codec_name='ffv1', bits_per_raw_sample=str(DEPTH))
    if any(facts.get(k) != v for k, v in expected.items()):
        raise base.InventoryError('actual_interlace_header_not_authored:' + json.dumps(facts, sort_keys=True))
    # Separate bounded decoded evidence: a correct stream summary cannot stand
    # in for actual frame parity. Nine packets expose an unexpected ninth frame.
    frame_output, frame_witness = color.tool(['/usr/bin/ffprobe', '-v', 'error', '-threads', '1',
        '-max_alloc', '67108864', '-probesize', '8388608', '-analyzeduration', '2000000',
        '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'matroska', '-select_streams', 'v:0',
        '-read_intervals', '%+#9', '-show_frames', '-show_entries',
        'frame=interlaced_frame,top_field_first', '-of', 'json', '-i', '/proc/self/fd/0'],
        fd, deadline, output_cap=65536)
    frame_payload = json.loads(frame_output)
    frames = frame_payload.get('frames') if isinstance(frame_payload, dict) else None
    def flag_fact(value):
        # Failure evidence is restricted to known fields and bounded scalars;
        # arbitrary malformed metadata strings/objects are never dumped.
        return {'type': type(value).__name__, 'value': value if type(value) in (int, bool) and value in (0, 1) else None}
    observed = [{'index': index, 'frame_type': type(frame).__name__,
                 'interlaced_frame': flag_fact(frame.get('interlaced_frame')) if isinstance(frame, dict) else None,
                 'top_field_first': flag_fact(frame.get('top_field_first')) if isinstance(frame, dict) else None}
                for index, frame in enumerate(frames[:9])] if isinstance(frames, list) else []
    evidence = {'frames_type': type(frames).__name__, 'count': len(frames) if isinstance(frames, list) else None,
                'first9': observed}
    if not isinstance(frames, list) or len(frames) != 8:
        raise base.InventoryError('actual_interlace_decoded_frame_count:' + json.dumps(evidence, sort_keys=True))
    expected_interlaced = 0 if order == 'progressive' else 1
    expected_top = 1 if order == 'tt' else 0
    for index, frame in enumerate(frames):
        if (not isinstance(frame, dict)
                or type(frame.get('interlaced_frame')) is not int
                or type(frame.get('top_field_first')) is not int
                or frame['interlaced_frame'] != expected_interlaced
                or frame['top_field_first'] != expected_top):
            raise base.InventoryError('actual_interlace_decoded_parity_not_authored:' +
                                      json.dumps({'failed_index': index, **evidence}, sort_keys=True))
    roundtrip, source_witness = color.tool(['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1',
        '-noautorotate', '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'matroska', '-i', '/proc/self/fd/0',
        '-map', '0:v:0', '-an', '-sn', '-dn', '-c:v', 'rawvideo', '-pix_fmt', PIXEL_FORMAT, '-threads', '1',
        '-fps_mode', 'passthrough', '-f', 'rawvideo', 'pipe:1'], fd, deadline, output_cap=2 * 1024**2)
    if roundtrip != literal:
        raise base.InventoryError('interlace_literal_roundtrip_mismatch')
    time_base = facts.get('time_base')
    if not isinstance(time_base, str) or len(time_base) > 64 or time_base.count('/') != 1:
        raise base.InventoryError('interlace_source_time_base')
    numerator, denominator = (int(value) for value in time_base.split('/'))
    if numerator <= 0 or denominator <= 0:
        raise base.InventoryError('interlace_source_time_base')
    coarse = denominator % (50 * numerator) != 0
    return {'coarse_timebase_diagnostic': {'status': 'VERIFIED' if coarse else 'NOT_VERIFIED',
                'reason': 'actual source timebase cannot represent20ms' if coarse else 'actual source timebase represents20ms; no wrong-demux discriminator claim'}, 'actual_facts': facts, 'logical_parity': {'tt': 'tff', 'bb': 'bff', 'progressive': 'progressive'}[order], 'decoded_frame_flags': frames, 'decoded_flags_supervision': frame_witness, 'header_supervision': witness, 'source_supervision': source_witness,
            'literal_sha256': hashlib.sha256(literal).hexdigest(), 'roundtrip_sha256': hashlib.sha256(roundtrip).hexdigest()}


def check_frame(data, order, index):
    if len(data) != WIDTH * HEIGHT * 4 or any(a != 255 for a in data[3::4]):
        raise base.InventoryError('interlace_shape_alpha')
    expected = 32 + (16 if order == 'progressive' else 8) * index
    retained_parity = (index % 2 if order == 'tt' else 1 - index % 2)
    retained = interpolated = 0
    worst = 0
    for row in range(HEIGHT):
        for x in range(WIDTH):
            # Boundary fields only claim literal retained rows. Interior fields
            # use the preregistered flat linear temporal ramp interpolation oracle.
            is_retained = order == 'progressive' or row % 2 == retained_parity
            if not is_retained and not (2 <= index <= 13 and 8 <= row < 56 and 8 <= x < 56):
                continue
            at = (row * WIDTH + x) * 4
            error = max(abs(data[at + c] - expected) for c in range(3))
            worst = max(worst, error)
            if error > TOLERANCE:
                raise base.InventoryError(f'interlace_numeric_mismatch:field{index}:row{row}:error{error}')
            retained += int(is_retained)
            interpolated += int(not is_retained)
    return {'max_error': worst, 'retained_pixels': retained, 'interpolated_pixels': interpolated}


def check_timing(payload, order, start_field):
    frames = payload.get('frames')
    count = 8 if order == 'progressive' else 16 - start_field
    step = 2 * STEP_NS if order == 'progressive' else STEP_NS
    if not isinstance(frames, list) or len(frames) != count or payload.get('eof_observed') is not True:
        raise base.InventoryError('interlace_exact_count_eof')
    for i, frame in enumerate(frames):
        expected = {'source_pts_ns': (i + start_field) * step, 'pts_ns': i * step, 'duration_ns': step,
                    'width': 64, 'height': 64, 'stride': 256, 'bytes': 16384, 'opaque': True}
        if any(frame.get(k) != v for k, v in expected.items()):
            raise base.InventoryError('interlace_exact_timing_shape')
    if frames[-1]['source_pts_ns'] + frames[-1]['duration_ns'] != 320_000_000:
        raise base.InventoryError('interlace_exact_end')


def candidate(order, fd, decoder_fd, directory, deadline, budget, start_field=0):
    directory.mkdir()
    count = 8 if order == 'progressive' else 16 - start_field
    mode = f'seek:{start_field * STEP_NS}' if start_field else 'eof'
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    code, out, err = base.run_owned([f'/proc/self/fd/{decoder_fd}', str(directory), str(count), '8000',
                                   str(16 * 16384), mode], fd, deadline, (decoder_fd,), case_timeout=10,
                                   witness=witness, rss_limit=decode.RSS_LIMIT, require_clean_exit=True)
    payload = json.loads(out)
    if code != 0 or not isinstance(payload, dict):
        raise base.InventoryError('interlace_helper_protocol')
    stop = payload.get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != [] or (payload.get('error') or {}).get('kind') == 'cleanup':
        raise base.RetirementError('interlace_stop_unconfirmed')
    if payload.get('decode') != 'ok' or payload.get('error') is not None:
        raise base.InventoryError('interlace_decode_failed:' + json.dumps(payload.get('error')))
    check_timing(payload, order, start_field)
    artifacts, _ = decode.verify_frames(payload, directory, deadline, budget, 16 * 16384)
    checks = []
    for index, artifact in enumerate(artifacts):
        raw_fd = base.secure_open(directory / artifact['file'])
        try:
            pixels = os.pread(raw_fd, 16385, 0)
        finally:
            os.close(raw_fd)
        checks.append(check_frame(pixels, order, index + start_field))
    return {'status': 'VERIFIED', 'scope': 'literal_retained_rows_and_flat_ramp_interior_only',
            'start_field': start_field, 'profile': payload, 'artifacts': artifacts, 'numeric': checks,
            'supervision': witness, 'stderr': err.decode('utf-8', errors='replace')}


def candidate_lifecycle(order, fd, decoder_fd, directory, deadline):
    directory.mkdir()
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    code, out, err = base.run_owned([f'/proc/self/fd/{decoder_fd}', str(directory), '16', '8000',
                                   '671744', 'interlaced-fixture'], fd, deadline, (decoder_fd,),
                                   case_timeout=10, witness=witness, rss_limit=decode.RSS_LIMIT,
                                   require_clean_exit=True)
    (directory.parent/'helper.json').write_bytes(out)
    (directory.parent/'helper.stderr').write_bytes(err)
    payload = json.loads(out)
    stop = payload.get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
        raise base.RetirementError('interlace_lifecycle_cleanup')
    if code != 0 or payload.get('decode') != 'ok' or payload.get('error') is not None:
        raise base.InventoryError('interlace_lifecycle_decode:' + json.dumps(payload.get('error')))
    stages = payload.get('stages')
    if not isinstance(stages,list) or len(stages) != 3:
        raise base.InventoryError('interlace_lifecycle_stages')
    checks, hashes, names = [], [], set()
    for stage, fact in enumerate(stages):
        start, count = (7,9) if stage == 2 else (0,16)
        if fact.get('stage') != stage or fact.get('eof') is not True or fact.get('children_after_eof') != []:
            raise base.RetirementError('interlace_lifecycle_eof_cleanup')
        frames = fact.get('frames')
        if not isinstance(frames,list) or len(frames) != count or fact.get('cycle_duration_ns') != count*STEP_NS:
            raise base.InventoryError('interlace_lifecycle_count_end')
        stage_hashes = []
        for i, frame in enumerate(frames):
            name = f'stage-{stage}-frame-{i}.rgba'
            expected = dict(file=name,alpha='Opaque',source_pts_ns=(start+i)*STEP_NS,
                pts_ns=i*STEP_NS,duration_ns=STEP_NS,width=64,height=64,stride=256,bytes=16384)
            if frame != expected:
                raise base.InventoryError('interlace_lifecycle_pts_shape')
            raw_fd = base.secure_open(directory/name)
            try:
                pixels = os.pread(raw_fd,16385,0)
            finally:
                os.close(raw_fd)
            checks.append(check_frame(pixels,order,start+i))
            stage_hashes.append(hashlib.sha256(pixels).hexdigest())
            names.add(name)
        hashes.append(stage_hashes)
    if hashes[0] != hashes[1] or hashes[0][7:] != hashes[2]:
        raise base.InventoryError('interlace_restart_seek_pixels')
    if {p.name for p in directory.iterdir()} != names:
        raise base.InventoryError('interlace_lifecycle_artifacts')
    return dict(profile=payload,numeric=checks,sha256_by_stage=hashes,supervision=witness,
                stderr=err.decode('utf-8',errors='replace'),scope='all_retained_rows_plus_preregistered_ramp_interior')


def main():
    global DEPTH, SUBSAMPLING, PIXEL_FORMAT, CASES
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--depth', type=int, choices=(8,10,12), default=8)
    parser.add_argument('--subsampling', choices=('420','422','444'), default='444')
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--preflight-only', action='store_true')
    parser.add_argument('--timeout', type=float, default=120)
    args = parser.parse_args()
    if not 0 < args.timeout <= 180:
        parser.error('timeout cap180s')
    DEPTH, SUBSAMPLING = args.depth, args.subsampling
    if DEPTH == 8 and SUBSAMPLING != '444':
        parser.error('existing8bit fixture profile is444 only')
    PIXEL_FORMAT = f'yuv{SUBSAMPLING}p{DEPTH}le' if DEPTH > 8 else 'yuv444p'
    CASES = ('tt','bb') if DEPTH > 8 else ('tt','bb','progressive')
    deadline = time.monotonic() + args.timeout
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, base.cancelled)
    output = Path(args.output).absolute()
    output.mkdir(mode=0o700, exist_ok=False, parents=True)
    budget = [1024**3]
    results = []
    decoder_fd = None
    tools = {}
    setup_error = None
    try:
        decoder_fd = base.secure_open(args.decoder)
        for name, path in [('decoder', args.decoder), ('ffmpeg', '/usr/bin/ffmpeg'), ('ffprobe', '/usr/bin/ffprobe')]:
            fd = base.secure_open(path)
            try:
                digest, identity = base.hash_fd(fd, deadline, budget)
                tools[name] = {'path': str(path), 'sha256': digest, 'identity': identity}
                if name != 'decoder':
                    with open('/dev/null', 'rb') as empty:
                        code, version, diagnostics = base.run_owned([f'/proc/self/fd/{fd}', '-version'], empty, deadline, (fd,), require_clean_exit=True)
                    if code != 0:
                        raise base.InventoryError('interlace_tool_version_failed')
                    tools[name].update(version=version.decode(), stderr=diagnostics.decode())
            finally:
                os.close(fd)
    except (OSError, ValueError, base.InventoryError) as error:
        setup_error = str(error)
        if isinstance(error, base.RetirementError):
            base.terminal(str(error))
    halt_reason = setup_error
    try:
        for order in CASES:
            result = {'id': order, 'status': 'NOT_RUN'}
            if base.TERMINAL_REASON is None and halt_reason is None and not base.CANCELLED:
                fd = None
                try:
                    directory = output / order
                    directory.mkdir()
                    encoded, literal, generation = generate(order, directory, deadline)
                    fd = base.secure_open(encoded)
                    before = base.hash_fd(fd, deadline, budget)
                    result.update(preflight=preflight(order, fd, literal, deadline), generation=generation)
                    if not args.preflight_only:
                        if DEPTH > 8:
                            result['lifecycle'] = candidate_lifecycle(order,fd,decoder_fd,directory/'decoded',deadline)
                        else:
                            result['full'] = candidate(order, fd, decoder_fd, directory / 'full', deadline, budget)
                        if DEPTH == 8 and order != 'progressive':
                            result['seek'] = candidate(order, fd, decoder_fd, directory / 'seek', deadline, budget, 7)
                    if base.hash_fd(fd, deadline, budget) != before:
                        raise base.InventoryError('interlace_fixture_changed')
                    result['status'] = 'VERIFIED'
                except (OSError, ValueError, TypeError, KeyError, base.InventoryError) as error:
                    result.update(status='FAILED', reason=str(error))
                    halt_reason = str(error)
                    if isinstance(error, base.RetirementError):
                        base.terminal(str(error))
                finally:
                    if fd is not None:
                        os.close(fd)
            if result['status'] == 'NOT_RUN':
                result['reason'] = halt_reason or base.TERMINAL_REASON or 'cancelled'
            results.append(result)
            (output / (order + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        post = {}
        for name, record in tools.items():
            try:
                fd = base.secure_open(record['path'])
                try:
                    post[name] = base.hash_fd(fd, deadline, budget) == (record['sha256'], tuple(record['identity']))
                finally:
                    os.close(fd)
            except (OSError, base.InventoryError) as error:
                post[name] = str(error)
        source_error = None
        try:
            sources_ok = all(hashlib.sha256(p.read_bytes()).hexdigest() == SOURCE_HASHES[str(p)] for p in SOURCE_FILES)
        except OSError as error:
            sources_ok = False
            source_error = str(error)
        receipt = {'scope': 'ACTUAL_FIELD_ORDER_LITERAL_STORAGE_ONLY' if args.preflight_only else 'BWDIF_LITERAL_RAMP_SEEK_PROGRESSIVE_CPU',
                   'depth':DEPTH,'subsampling':SUBSAMPLING,'denominator': len(CASES), 'results': results,
                   'limitations': ['uniform ramp does not prove temporal-history quality or arbitrary motion',
                       'coarse-timebase discriminator is separately NOT_VERIFIED when source TB represents20ms'], 'tools': tools, 'tools_postchecks': post,
                   'source_hashes': SOURCE_HASHES, 'sources_unchanged': sources_ok, 'setup_error': setup_error,
                   'terminal_retirement_fault': base.TERMINAL_REASON, 'halt_reason': halt_reason, 'source_error': source_error, 'tolerance': TOLERANCE,
                   'complete': sources_ok and setup_error is None and not base.CANCELLED and base.TERMINAL_REASON is None and all(post.get(k) is True for k in ('decoder', 'ffmpeg', 'ffprobe')) and all(r['status'] == 'VERIFIED' for r in results)}
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)


if __name__ == '__main__':
    raise SystemExit(main())
