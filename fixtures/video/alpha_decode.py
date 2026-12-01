#!/usr/bin/env python3
"""Two authored RGBA frames: lossless alpha storage and actual CPU decoder proof."""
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
CASES = {'ffv1': ('ffv1', 'bgra', 'matroska', 'alpha.mkv'),
         'qtrle': ('qtrle', 'argb', 'mov', 'alpha.mov')}
WIDTH, HEIGHT, FRAME_BYTES = 8, 4, 128
# Authored encoded-sRGB RGB remains colored even where alpha=0. No decoder,
# encoder, filter or sampled candidate supplies these expected bytes.
PIXELS = ((240, 32, 16, 0), (64, 192, 32, 64),
          (32, 64, 224, 128), (16, 128, 240, 255))
SOURCE_FILES = (Path(__file__), Path(color.__file__), Path(color.oracle.__file__),
                Path(decode.__file__), Path(base.__file__), base._RUNNER_PATH)
SOURCE_HASHES = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in SOURCE_FILES}


def literal_frame(index):
    return bytes(c for row in range(HEIGHT) for x in range(WIDTH)
                 for c in PIXELS[(x + row + index) % len(PIXELS)])


def matte(pixel, background):
    """Exact integer reference for one encoded-RGB premultiply/opaque composition."""
    return tuple((pixel[c] * pixel[3] + background[c] * (255 - pixel[3]) + 127) // 255
                 for c in range(3))


def validate_header(case, raw):
    streams = raw.get('streams') if isinstance(raw, dict) else None
    if not isinstance(streams, list) or len(streams) != 1 or not isinstance(streams[0], dict):
        raise base.InventoryError('alpha_header_stream')
    facts = streams[0]
    codec, pixel_format, _, _ = CASES[case]
    if any(facts.get(k) != v for k, v in {'width': WIDTH, 'height': HEIGHT,
                                        'codec_name': codec, 'pix_fmt': pixel_format}.items()):
        raise base.InventoryError('alpha_storage_header:' + json.dumps(facts, sort_keys=True))
    tags = facts.get('tags', {})
    if not isinstance(tags, dict):
        raise base.InventoryError('alpha_storage_tags')
    for key, marker in tags.items():
        if key.lower() == 'alpha_mode' and marker not in (None, '1'):
            raise base.InventoryError('alpha_storage_marker')
    return facts


def generate(case, directory, deadline):
    codec, pixel_format, container, filename = CASES[case]
    literal = literal_frame(0) + literal_frame(1)
    raw = directory / 'literal.rgba'
    raw.write_bytes(literal)
    encoded = directory / filename
    argv = ['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1', '-filter_threads', '1',
            '-f', 'rawvideo', '-pixel_format', 'rgba', '-video_size', '8x4', '-framerate', '10',
            '-i', '/proc/self/fd/0', '-frames:v', '2', '-an', '-sn', '-dn', '-c:v', codec,
            '-threads', '1', '-pix_fmt', pixel_format,
            '-vf', 'setparams=range=pc:colorspace=gbr:color_trc=iec61966-2-1:color_primaries=bt709',
            '-color_range', 'pc', '-colorspace', 'gbr', '-color_trc', 'iec61966-2-1',
            '-color_primaries', 'bt709', '-f', container, '-fs', '1048576', str(encoded)]
    fd = base.secure_open(raw)
    try:
        _, witness = color.tool(argv, fd, deadline)
    finally:
        os.close(fd)
    if encoded.stat().st_size > 1024**2:
        raise base.InventoryError('alpha_encoded_cap')
    return encoded, witness


def preflight(case, fd, deadline):
    container = CASES[case][2]
    output, witness = color.tool(['/usr/bin/ffprobe', '-v', 'error', '-threads', '1',
        '-max_alloc', '67108864', '-probesize', '8388608', '-analyzeduration', '2000000',
        '-protocol_whitelist', 'file,pipe', '-format_whitelist', container, '-select_streams', 'v:0',
        '-show_entries', 'stream=width,height,codec_name,pix_fmt,color_space,color_range,color_transfer,color_primaries:stream_tags=alpha_mode,ALPHA_MODE',
        '-of', 'json', '-i', '/proc/self/fd/0'], fd, deadline, output_cap=65536)
    facts = validate_header(case, json.loads(output))
    # Storage feasibility crosscheck only; expected bytes are the authored literal,
    # not this roundtrip. Production decoder is independently checked below.
    raw, roundtrip = color.tool(['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1',
        '-noautorotate', '-protocol_whitelist', 'file,pipe', '-format_whitelist', container,
        '-i', '/proc/self/fd/0', '-map', '0:v:0', '-an', '-sn', '-dn', '-c:v', 'rawvideo',
        '-pix_fmt', 'rgba', '-threads', '1', '-fps_mode', 'passthrough', '-f', 'rawvideo', 'pipe:1'],
        fd, deadline, output_cap=257)
    if raw != literal_frame(0) + literal_frame(1):
        raise base.InventoryError('alpha_literal_storage_roundtrip')
    return {'facts': facts, 'header_supervision': witness, 'roundtrip_supervision': roundtrip,
            'literal_sha256': hashlib.sha256(raw).hexdigest()}


def verify(payload, directory):
    if not isinstance(payload, dict):
        raise base.InventoryError('alpha_helper_protocol')
    stop = payload.get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
        raise base.RetirementError('alpha_stop_unconfirmed')
    if payload.get('decode') != 'ok' or 'error' not in payload or payload['error'] is not None:
        if isinstance(payload.get('error'), dict) and payload['error'].get('kind') == 'cleanup':
            raise base.RetirementError('alpha_decoder_cleanup')
        raise base.InventoryError('alpha_decode_failed')
    info = payload.get('info', {})
    if info.get('alpha') != 'Straight' or info.get('width') != 8 or info.get('height') != 4:
        raise base.InventoryError('alpha_info_contract')
    stages = payload.get('stages')
    if not isinstance(stages, list) or len(stages) != 3:
        raise base.InventoryError('alpha_stage_count')
    artifacts = []
    for stage, fact in enumerate(stages):
        count = 1 if stage == 2 else 2
        if fact.get('stage') != stage or fact.get('eof') is not True or fact.get('children_after_eof') != []:
            raise base.RetirementError('alpha_eof_restart_unconfirmed')
        records = fact.get('frames')
        if not isinstance(records, list) or len(records) != count:
            raise base.InventoryError('alpha_exact_count')
        if fact.get('cycle_duration_ns') != count * 100_000_000:
            raise base.InventoryError('alpha_actual_cycle')
        for i, frame in enumerate(records):
            source_index = 1 if stage == 2 else i
            name = f'stage-{stage}-frame-{i}.rgba'
            expected = {'file': name, 'alpha': 'Straight', 'source_pts_ns': source_index * 100_000_000,
                        'pts_ns': i * 100_000_000, 'duration_ns': 100_000_000,
                        'width': 8, 'height': 4, 'stride': 32, 'bytes': FRAME_BYTES}
            if frame != expected:
                raise base.InventoryError('alpha_exact_pts_shape_mode')
            fd = base.secure_open(directory / name)
            try:
                data = os.pread(fd, FRAME_BYTES + 1, 0)
            finally:
                os.close(fd)
            if data != literal_frame(source_index):
                raise base.InventoryError('alpha_literal_rgba_mismatch')
            artifacts.append({'file': name, 'sha256': hashlib.sha256(data).hexdigest(), 'bytes': len(data)})
    if {p.name for p in directory.iterdir()} != {a['file'] for a in artifacts}:
        raise base.InventoryError('alpha_unexpected_artifact')
    return artifacts


def candidate(fd, decoder_fd, directory, deadline):
    directory.mkdir()
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    code, out, err = base.run_owned([f'/proc/self/fd/{decoder_fd}', str(directory), '2', '8000', '640', 'alpha-fixture'],
        fd, deadline, (decoder_fd,), case_timeout=10, witness=witness, rss_limit=decode.RSS_LIMIT, require_clean_exit=True)
    # Bounded forensic helper output survives a failed validation as well.
    (directory.parent / 'helper.json').write_bytes(out)
    (directory.parent / 'helper.stderr').write_bytes(err)
    payload = json.loads(out)
    # Cleanup errors are classified before process/status errors.
    artifacts = verify(payload, directory)
    if code != 0:
        raise base.InventoryError('alpha_helper_exit')
    return {'profile': payload, 'artifacts': artifacts, 'supervision': witness,
            'stderr': err.decode('utf-8', errors='replace')}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--preflight-only', action='store_true')
    parser.add_argument('--timeout', type=float, default=60)
    args = parser.parse_args()
    if not 0 < args.timeout <= 60:
        parser.error('alpha timeout cap60s')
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
                        result['decode'] = candidate(fd, decoder_fd, directory / 'decoded', deadline)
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
        receipt = {'scope': 'ALPHA_STORAGE_ONLY' if args.preflight_only else 'ACTUAL_STRAIGHT_RGBA_CPU_EOF_RESTART_SEEK',
                   'denominator': 2, 'results': results, 'tools': tools, 'tools_postchecks': post,
                   'setup_error': setup_error, 'halt_reason': halt, 'terminal_retirement_fault': base.TERMINAL_REASON,
                   'source_hashes': SOURCE_HASHES, 'sources_unchanged': unchanged,
                   'pixel_tolerance': 0, 'expected_bytes': 'authored literal, not FFmpeg output',
                   'complete': setup_error is None and unchanged and not base.CANCELLED and base.TERMINAL_REASON is None
                   and all(post.get(k) is True for k in ('decoder', 'ffmpeg', 'ffprobe'))
                   and len(results) == 2 and all(r['status'] == 'VERIFIED' for r in results)}
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)


if __name__ == '__main__':
    raise SystemExit(main())
