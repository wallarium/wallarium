#!/usr/bin/env python3
"""B3 original literal-plane numeric/color/geometry controls; CPU only, no GPU/audio."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import time

import color_contract as oracle
import decode_inventory as decode

base = decode.base
UNKNOWN = (None, 'unknown', 'unspecified', 'reserved')
_SOURCE_FILES = (Path(__file__), Path(oracle.__file__), Path(decode.__file__), Path(base.__file__), base._RUNNER_PATH)
_SOURCE_HASHES = {str(path): hashlib.sha256(path.read_bytes()).hexdigest() for path in _SOURCE_FILES}
CORNERS = ((255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 0))
MATRICES = {90: [0, -65536, 0, 65536, 0, 0, 0, 0, 1073741824],
            180: [-65536, 0, 0, 0, -65536, 0, 0, 0, 1073741824],
            270: [0, 65536, 0, -65536, 0, 0, 0, 0, 1073741824]}


def cases():
    result = [dict(case, width=64, rotation=0, sar=1) for case in oracle.cases()]
    for rotation, sar in ((0, 1), (90, 1), (180, 1), (270, 1), (0, 2), (90, 2), (270, 2)):
        result.append({'id': f'geometry-{rotation}-sar{sar}', 'width': 64, 'height': 32,
                       'rotation': rotation, 'sar': sar, 'family': 'geometry', 'tagged': True,
                       'pix_fmt': 'rgb24', 'matrix': 'gbr', 'range': 'pc',
                       'primaries': 'bt709', 'transfer': 'iec61966-2-1'})
    standard = 'smpte170m'
    patches = (oracle.YUV_PATCH, oracle.PRIMARY_PATCH, (16, 128, 128), (126, 128, 128))
    result.append({'id': 'sd576-default-sar3of2-rotate90', 'width': 640, 'height': 576,
                   'rotation': 90, 'sar': 1, 'sar_num': 3, 'sar_den': 2, 'pix_fmt': 'yuv444p', 'family': 'defaults',
                   'tagged': False, 'matrix': standard, 'range': 'tv', 'primaries': standard,
                   'transfer': standard, 'patches': patches,
                   'expected': tuple(oracle.expected_rgb(p, standard, False, standard, standard) for p in patches)})
    return result


def ratio(case):
    return case.get('sar_num', case['sar']), case.get('sar_den', 1)


def planes(case):
    width, height, fmt = case['width'], case['height'], case['pix_fmt']
    if fmt in ('bgr0', 'rgb24'):
        result = bytearray()
        for y in range(height):
            for x in range(width):
                if case['family'] == 'geometry':
                    color = CORNERS[(2 if y >= height // 2 else 0) + (1 if x >= width // 2 else 0)]
                else:
                    color = case['patches'][x * 4 // width]
                result.extend((*reversed(color), 0) if fmt == 'bgr0' else color)
        return bytes(result)
    return bytes(value for plane in range(3) for _y in range(height)
                 for x in range(width) for value in [case['patches'][x * 4 // width][plane]])


def tool(argv, fd, deadline, *, output_cap=base.MAX_OUTPUT):
    os.lseek(fd, 0, os.SEEK_SET)
    witness = {}
    code, output, stderr = base.run_owned(argv, fd, deadline, case_timeout=10,
                                         witness=witness, rss_limit=decode.RSS_LIMIT,
                                         require_clean_exit=True, output_cap=output_cap)
    if code != 0:
        raise base.InventoryError('fixture_tool_failed:' + stderr.decode('utf-8', errors='replace')[:1024])
    return output, witness


def header(fd, deadline):
    output, witness = tool(['/usr/bin/ffprobe', '-v', 'error', '-threads', '1', '-max_alloc', '67108864',
                            '-probesize', '8388608', '-analyzeduration', '2000000',
                            '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'mov,matroska,webm,avi',
                            '-select_streams', 'v:0', '-show_entries',
                            'stream=width,height,pix_fmt,sample_aspect_ratio,color_space,color_range,color_transfer,color_primaries:stream_tags=rotate:stream_side_data=side_data_type,rotation,displaymatrix',
                            '-of', 'json', '-i', '/proc/self/fd/0'], fd, deadline, output_cap=65536)
    facts = json.loads(output)
    if not isinstance(facts, dict):
        raise base.InventoryError('fixture_header_protocol')
    streams = facts.get('streams')
    if not isinstance(streams, list) or len(streams) != 1 or not isinstance(streams[0], dict):
        raise base.InventoryError('fixture_header_protocol')
    return streams[0], witness


def generate(case, directory, deadline):
    literal = planes(case)
    raw = directory / 'literal.planes'
    raw.write_bytes(literal)
    mov = case['rotation'] != 0 or case['family'] == 'geometry'
    encoded = directory / ('encoded.mov' if mov else 'encoded.mkv')
    # MOV rawvideo did not retain explicit pc range in the actual preflight.
    # Lossless RGB H.264 can signal this in SPS VUI as well as container metadata;
    # actual header and byte-exact packed-RGB roundtrip remain mandatory below.
    codec = ('libx264rgb' if case['pix_fmt'] == 'rgb24' else 'libx264') if mov else ('ljpeg' if case['pix_fmt'] == 'yuvj444p' else 'ffv1')
    argv = ['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-max_alloc', '67108864',
            '-threads', '1', '-filter_threads', '1', '-f', 'rawvideo', '-pixel_format', case['pix_fmt'],
            '-video_size', f"{case['width']}x{case['height']}", '-framerate', '1', '-i', '/proc/self/fd/0',
            '-frames:v', '1', '-an', '-sn', '-dn', '-c:v', codec, '-threads', '1', '-pix_fmt', 'bgr0' if case['family'] == 'rgb' else case['pix_fmt']]
    if codec in ('libx264', 'libx264rgb'):
        argv += ['-qp', '0', '-preset', 'ultrafast']
    sar_num, sar_den = ratio(case)
    filters = []
    if sar_num != sar_den:
        filters.append(f"setsar={sar_num}/{sar_den}")
    if case['tagged']:
        # setparams labels actual frames without changing literal sample values;
        # output codec options alone did not preserve these tags in the first run.
        filters.append(f"setparams=range={case['range']}:colorspace={case['matrix']}:"
                       f"color_trc={case['transfer']}:color_primaries={case['primaries']}")
    if filters:
        argv += ['-vf', ','.join(filters)]
    if case['tagged']:
        argv += ['-colorspace', 'rgb' if case['matrix'] == 'gbr' else case['matrix'], '-color_trc', case['transfer'],
                 '-color_primaries', case['primaries'], '-color_range', case['range']]
    argv += ['-fs', '16777216', '-y', str(encoded)]
    fd = base.secure_open(raw)
    try:
        _, witness = tool(argv, fd, deadline)
    finally:
        os.close(fd)
    if case['rotation']:
        rotated = directory / 'rotated.mov'
        fd = base.secure_open(encoded)
        try:
            _, _ = tool(['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1',
                         '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'mov',
                         '-display_rotation:v:0', str(case['rotation'] if case['rotation'] != 270 else -90),
                         '-i', '/proc/self/fd/0', '-map', '0:v:0', '-c', 'copy',
                         '-fs', '16777216', '-y', str(rotated)], fd, deadline)
        finally:
            os.close(fd)
        encoded = rotated
    if encoded.stat().st_size > 16 * 1024**2:
        raise base.InventoryError('fixture_encoded_byte_limit')
    return encoded, literal, witness


def validate_header(case, facts):
    if facts.get('width') != case['width'] or facts.get('height') != case['height']:
        raise base.InventoryError('fixture_encoded_extent')
    if case['pix_fmt'] != 'yuvj444p':
        expected_format = 'bgr0' if case['family'] == 'rgb' else 'gbrp' if case['family'] == 'geometry' else 'yuv444p'
        if facts.get('pix_fmt') != expected_format:
            raise base.InventoryError('fixture_stored_pixel_format_not_preserved')
    sar_num, sar_den = ratio(case)
    if sar_num != sar_den and facts.get('sample_aspect_ratio') != f"{sar_num}:{sar_den}":
        raise base.InventoryError('fixture_SAR_not_preserved')
    if case['rotation']:
        sides = facts.get('side_data_list', [])
        display = [s for s in sides if s.get('side_data_type') == 'Display Matrix']
        if len(display) != 1:
            raise base.InventoryError('fixture_rotation_matrix_absent')
        values = [int(value) for line in display[0].get('displaymatrix', '').splitlines() if ':' in line
                  for value in line.split(':', 1)[1].split()]
        if values != MATRICES[case['rotation']] or int(display[0].get('rotation', 999)) % 360 != case['rotation']:
            raise base.InventoryError('fixture_not_predeclared_rotation_matrix')
    if case['family'] == 'rgb' and not case['tagged']:
        if any(facts.get(field) not in UNKNOWN for field in ('color_transfer', 'color_primaries')):
            raise base.InventoryError('fixture_required_RGB_missing_tags_not_preserved')
    if case['family'] == 'defaults' and not case['tagged']:
        if any(facts.get(field) not in UNKNOWN for field in ('color_space', 'color_transfer', 'color_primaries')):
            raise base.InventoryError('fixture_required_missing_color_tags_not_preserved')
    if case['pix_fmt'] == 'yuvj444p' and (facts.get('pix_fmt') != 'yuvj444p' or facts.get('color_range') not in UNKNOWN):
        return 'NOT_VERIFIED: lossless storage did not preserve yuvj444p plus missing range; codec-inferred pc is not a missing-range default test'
    if case['tagged']:
        expected = {'color_space': case['matrix'], 'color_transfer': case['transfer'],
                    'color_primaries': case['primaries'], 'color_range': case['range']}
        if any(facts.get(field) != value for field, value in expected.items()):
            raise base.InventoryError('fixture_explicit_color_tags_not_preserved')
    return None


def expected_pixel(case, x, y):
    rotation = case['rotation']
    sar_num, sar_den = ratio(case)
    square_width = (case['width'] * sar_num + sar_den // 2) // sar_den
    source_height = case['height']
    width, height = (source_height, square_width) if rotation in (90, 270) else (square_width, source_height)
    if case['family'] == 'geometry':
        # Literal corner permutations; never derived from candidate filter/header.
        permutation = {0: (0, 1, 2, 3), 90: (1, 3, 0, 2), 180: (3, 2, 1, 0), 270: (2, 0, 3, 1)}[rotation]
        quadrant = (2 if y >= height // 2 else 0) + (1 if x >= width // 2 else 0)
        return CORNERS[permutation[quadrant]], width, height
    if rotation == 90:
        patch = 3 - y * 4 // height
    elif rotation == 270:
        patch = y * 4 // height
    elif rotation == 180:
        patch = 3 - x * 4 // width
    else:
        patch = x * 4 // width
    return case['expected'][patch], width, height


def check_assumptions(case, facts, assumptions):
    missing = [key for key in ('color_space', 'color_range', 'color_transfer', 'color_primaries') if facts.get(key) in UNKNOWN]
    rgb = facts.get('pix_fmt') in ('rgb24', 'bgr24', 'bgr0', 'rgb0', 'bgra', 'rgba', 'gbrp')
    if rgb:
        messages = {'color_space': 'untagged RGB matrix assumed identity',
                    'color_range': 'untagged RGB range assumed full',
                    'color_transfer': 'untagged RGB transfer assumed sRGB',
                    'color_primaries': 'untagged RGB primaries assumed BT.709/sRGB'}
    else:
        messages = {'color_space': 'untagged HD matrix assumed BT.709' if case['height'] > 576 else 'untagged SD matrix assumed BT.601',
                    'color_range': 'untagged YUV range assumed limited (full for yuvj)',
                    'color_transfer': 'untagged YUV transfer assumed BT.709/BT.601 SDR',
                    'color_primaries': 'untagged YUV primaries assumed BT.709/BT.601 by height'}
    expected = sorted(messages[key] for key in missing)
    if not isinstance(assumptions, list) or sorted(assumptions) != expected:
        raise base.InventoryError('decoder_missing_field_assumptions_mismatch')
    return {'actual_missing_fields': missing, 'required_assumptions': expected,
            'source_height_for_defaults': case['height']}


def check_pixels(case, path, deadline):
    _, width, height = expected_pixel(case, 0, 0)
    fd = base.secure_open(path)
    try:
        if os.fstat(fd).st_size != width * height * 4:
            raise base.InventoryError('numeric_output_extent')
        checked, worst = 0, 0
        # Check every interior pixel, not a mean, thumbnail or fitted sample set.
        for y in range(4, height - 4):
            base.check(deadline)
            row = os.pread(fd, width * 4, y * width * 4)
            for x in range(4, width - 4):
                if case['family'] == 'geometry':
                    if abs(x - width // 2) < 4 or abs(y - height // 2) < 4:
                        continue
                elif case['rotation'] in (90, 270):
                    if any(abs(y - height * boundary // 4) < 4 for boundary in (1, 2, 3)):
                        continue
                elif any(abs(x - width * boundary // 4) < 4 for boundary in (1, 2, 3)):
                    continue
                expected, _, _ = expected_pixel(case, x, y)
                pixel = row[x * 4:x * 4 + 4]
                delta = max(abs(actual - reference) for actual, reference in zip(pixel[:3], expected))
                if len(pixel) != 4 or pixel[3] != 255 or delta > oracle.TOLERANCE:
                    raise base.InventoryError(f'numeric_pixel_mismatch:x={x},y={y},actual={list(pixel)},expected={expected},bound={oracle.TOLERANCE}')
                worst = max(worst, delta)
                checked += 1
        if checked == 0:
            raise base.InventoryError('no_numeric_interior_pixels')
        return {'checked_pixels': checked, 'max_channel_error': worst, 'bound': oracle.TOLERANCE,
                'alpha': 255, 'width': width, 'height': height}
    finally:
        os.close(fd)


def run_case(case, decoder_fd, ffprobe_fd, directory, deadline, hash_budget, artifact_budget, *, metadata_only=False):
    result = {'id': case['id'], 'status': 'NOT_RUN', 'contract': case}
    if base.TERMINAL_REASON is not None:
        return {**result, 'reason': base.TERMINAL_REASON}
    stage = 'fixture_generation'
    try:
        directory.mkdir(mode=0o700)
        encoded, literal, generation = generate(case, directory, deadline)
        result.update(literal_sha256=hashlib.sha256(literal).hexdigest(), generation_supervision=generation)
        stage = 'fixture_storage_validation'
        fd = base.secure_open(encoded)
        try:
            facts, witness = header(fd, deadline)
            result.update(encoded_facts=facts, header_supervision=witness)
            constraint = validate_header(case, facts)
            # This separate codec pass checks only literal-plane lossless storage,
            # never production color conversion or the numeric RGB expectation.
            decoded_planes, source_witness = tool(['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-threads', '1',
                '-noautorotate', '-protocol_whitelist', 'file,pipe', '-format_whitelist', 'mov,matroska,webm,avi',
                '-i', '/proc/self/fd/0', '-map', '0:v:0', '-frames:v', '1', '-an', '-sn', '-dn',
                '-c:v', 'rawvideo', '-pix_fmt', case['pix_fmt'], '-threads', '1', '-f', 'rawvideo', 'pipe:1'],
                fd, deadline, output_cap=2 * 1024**2)
            result['source_planes_sha256'] = hashlib.sha256(decoded_planes).hexdigest()
            result['source_plane_supervision'] = source_witness
            if decoded_planes != literal:
                raise base.InventoryError('lossless_literal_planes_not_preserved')
            digest, _ = base.hash_fd(fd, deadline, hash_budget)
        finally:
            os.close(fd)
        if constraint:
            return {**result, 'status': 'NOT_VERIFIED', 'reason': constraint}
        if metadata_only:
            return {**result, 'status': 'VERIFIED', 'scope': 'FIXTURE_HEADER_AND_LITERAL_ROUNDTRIP_ONLY_NO_CANDIDATE_DECODE'}
        stage = 'candidate_decode'
        synthetic = {'case_id': case['id'], 'entrypoint': encoded.name, 'private_path': str(directory),
                     'content': {'files': [{'path': encoded.name, 'status': 'HASHED', 'sha256': digest}]}}
        decoded = decode.decode_case(synthetic, decoder_fd, ffprobe_fd, directory / 'decoded', deadline,
                                     1, 10, hash_budget, artifact_budget)
        result['decode'] = decoded
        if decoded.get('decode') != 'ok':
            raise base.InventoryError('numeric_candidate_decode_failed')
        _, expected_width, expected_height = expected_pixel(case, 0, 0)
        frame = decoded['prefix']['frames'][0]
        if (frame['width'], frame['height'], frame['stride']) != (expected_width, expected_height, expected_width * 4):
            raise base.InventoryError('numeric_output_shape_not_predeclared_geometry')
        result['missing_tag_coverage'] = check_assumptions(case, facts, decoded['prefix']['info']['color_assumptions'])
        result['numeric'] = check_pixels(case, directory / 'decoded/frame-00.rgba', deadline)
        result['status'] = 'VERIFIED'
    except (OSError, ValueError, TypeError, KeyError, base.InventoryError) as error:
        if isinstance(error, base.RetirementError):
            base.terminal(str(error))
        constraint = case['pix_fmt'] == 'yuvj444p' and stage in ('fixture_generation', 'fixture_storage_validation') and base.TERMINAL_REASON is None and not isinstance(error, base.RetirementError)
        result.update(status='NOT_VERIFIED' if constraint else 'FAILED', reason=str(error), stage=stage)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--timeout', type=float, default=300)
    parser.add_argument('--fixture-preflight', action='store_true',
                        help='only fixed4 fixture headers/literal roundtrip; no candidate decode or numeric claim')
    args = parser.parse_args()
    selected = cases()
    if args.fixture_preflight:
        ids = ('rgb-tagged', 'matrix-smpte170m-limited', 'geometry-90-sar2', 'sd576-default-sar3of2-rotate90')
        by_id = {case['id']: case for case in selected}
        selected = [by_id[ident] for ident in ids]
    if not 0 < args.timeout <= 600:
        parser.error('timeout must be <=600s')
    deadline = time.monotonic() + args.timeout
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, base.cancelled)
    output = Path(args.output).absolute()
    output.mkdir(parents=True, mode=0o700, exist_ok=False)
    decoder_fd = ffprobe_fd = None
    budget, artifact_budget = [8 * 1024**3], [1024**3]
    initial = {}
    setup_error = None
    try:
        decoder_fd = base.secure_open(args.decoder)
        ffprobe_fd = base.secure_open('/usr/bin/ffprobe')
        for name, fd in (('decoder', decoder_fd), ('ffprobe', ffprobe_fd)):
            digest, identity = base.hash_fd(fd, deadline, budget)
            initial[name] = {'sha256': digest, 'identity': identity}
        for name in ('ffprobe', 'ffmpeg'):
            tool_fd = base.secure_open('/usr/bin/' + name)
            try:
                digest, identity = base.hash_fd(tool_fd, deadline, budget)
                with open('/dev/null', 'rb') as empty:
                    code, version, diagnostics = base.run_owned([f'/proc/self/fd/{tool_fd}', '-version'], empty,
                                                               deadline, (tool_fd,), require_clean_exit=True)
                if code != 0:
                    raise base.InventoryError('tool_version_failed')
                initial[name] = {'sha256': digest, 'identity': identity, 'version': version.decode(), 'stderr': diagnostics.decode()}
            finally:
                os.close(tool_fd)
    except (OSError, ValueError, base.InventoryError) as error:
        setup_error = str(error)
        base.terminal('color_tool_setup_failed:' + str(error))
    try:
        results = []
        for case in selected:
            result = run_case(case, decoder_fd, ffprobe_fd, output / case['id'], deadline, budget, artifact_budget,
                              metadata_only=args.fixture_preflight)
            results.append(result)
            (output / (case['id'] + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        checks = {}
        try:
            if decoder_fd is None or ffprobe_fd is None:
                raise base.InventoryError('tool_setup_incomplete')
            checks['decoder'] = base.hash_fd(decoder_fd, deadline, budget) == (initial['decoder']['sha256'], initial['decoder']['identity'])
            for tool_name in ('ffprobe', 'ffmpeg'):
                current = base.secure_open('/usr/bin/' + tool_name)
                try:
                    checks[tool_name] = base.hash_fd(current, deadline, budget) == (initial[tool_name]['sha256'], initial[tool_name]['identity'])
                finally:
                    os.close(current)
        except (OSError, KeyError, base.InventoryError) as error:
            checks['error'] = str(error)
        try:
            sources_unchanged = all(hashlib.sha256(path.read_bytes()).hexdigest() == _SOURCE_HASHES[str(path)] for path in _SOURCE_FILES)
        except OSError:
            sources_unchanged = False
        receipt = {'schema_version': 1, 'scope': ('FIXTURE4_HEADER_LITERAL_PREFLIGHT_NO_CANDIDATE_NUMERIC_CLAIM' if args.fixture_preflight else 'ORIGINAL_LITERAL_PLANES_NUMERIC_AND_GEOMETRY_CPU_ONLY'), 'denominator': len(selected),
                   'full_color_denominator': len(cases()), 'case_ids': [case['id'] for case in selected], 'results': results, 'tools': initial,
                   'tools_postchecks': checks, 'sources_unchanged': sources_unchanged,
                   'source_hashes': _SOURCE_HASHES, 'setup_error': setup_error,
                   'terminal_retirement_fault': base.TERMINAL_REASON,
                   'hash_bytes_read': 8 * 1024**3 - budget[0],
                   'complete': all(checks.get(name) is True for name in ('decoder', 'ffprobe', 'ffmpeg'))
                               and sources_unchanged and base.TERMINAL_REASON is None and not base.CANCELLED
                               and all(r['status'] == 'VERIFIED' for r in results)}
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)
        if ffprobe_fd is not None:
            os.close(ffprobe_fd)


if __name__ == '__main__':
    raise SystemExit(main())
