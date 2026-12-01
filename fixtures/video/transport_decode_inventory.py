#!/usr/bin/env python3
"""Bounded retained-file quality evidence; explicit private forced or production-policy modes."""
import argparse
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import signal
import stat
import time

_HELPER = Path(__file__).with_name('inventory.py')
_HELPER_SHA256 = hashlib.sha256(_HELPER.read_bytes()).hexdigest()
_SPEC = importlib.util.spec_from_file_location('video_inventory', _HELPER)
base = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(base)
MAX_FRAME = 8_388_608 * 4
MAX_CASE = 16 * MAX_FRAME
RSS_LIMIT = 2 * 1024**3
_SELF_SHA256 = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
CYCLE_CASES = ('7841bc8f88eb536cdb41b363', '3554c01b9aac2e827d302c15',
               '165332d24bb5d7e266862c98', 'b4a897a3dc8e5ef13b374436', '5389074f549b0c999233fbb7')
CYCLE_4K = '5a58e505fb4e80246e09c46e'
DEFAULT_WAIT_POLICY = 'readiness2ms'
TRANSPORT_PREFIX = 'WLR_VIDEO_TRANSPORT_V2 '


def packet_oracle(fd, ffprobe_fd, deadline):
    # Bounded encoded-packet prefix, not another decoder or a full packet scan.
    os.lseek(fd, 0, os.SEEK_SET)
    argv = [f'/proc/self/fd/{ffprobe_fd}', '-v', 'error', '-max_alloc', '67108864',
            '-max_pixels', '8388608', '-threads', '1', '-probesize', '8388608',
            '-analyzeduration', '2000000', '-protocol_whitelist', 'file,pipe',
            '-format_whitelist', 'mov,matroska,webm,avi', '-select_streams', 'v:0',
            '-read_intervals', '%+#64', '-show_packets', '-show_entries',
            'packet=pts,dts,duration,flags:stream=time_base', '-of', 'json', '-i', '/proc/self/fd/0']
    witness = {}
    code, out, err = base.run_owned(argv, fd, deadline, (ffprobe_fd,), case_timeout=5,
                                   witness=witness, rss_limit=RSS_LIMIT,
                                   require_clean_exit=True, output_cap=65536)
    if code != 0:
        raise base.InventoryError('packet_oracle_backend')
    facts = json.loads(out)
    if not isinstance(facts, dict) or len(facts.get('packets', [])) > 64:
        raise base.InventoryError('packet_oracle_protocol')
    return {'facts': facts, 'supervision': witness, 'stderr': err.decode('utf-8', errors='replace'),
            'scope': 'at_most_64_encoded_packets_not_fullscan_not_second_decoder'}


def compare_timing(frames, oracle):
    facts = oracle['facts']
    streams = facts.get('streams')
    if not isinstance(streams, list) or len(streams) != 1:
        raise base.InventoryError('oracle_timebase_unknown')
    parts = streams[0].get('time_base', '').split('/')
    if len(parts) != 2:
        raise base.InventoryError('oracle_timebase_unknown')
    numerator, denominator = map(int, parts)
    if numerator <= 0 or denominator <= 0:
        raise base.InventoryError('oracle_timebase_invalid')
    packets = facts.get('packets')
    if not isinstance(packets, list) or any(not isinstance(p, dict) for p in packets):
        raise base.InventoryError('oracle_packets_unknown')
    if any(type(p.get('pts')) is not int or type(p.get('duration')) is not int
           or p['duration'] <= 0 or 'D' in p.get('flags', '') for p in packets):
        raise base.InventoryError('oracle_packet_pts_duration_or_discard_unknown')
    ordered = sorted(packets, key=lambda p: p['pts'])
    if len(ordered) < len(frames) or len({p['pts'] for p in ordered}) != len(ordered):
        raise base.InventoryError('oracle_insufficient_or_duplicate_pts')
    first = ordered[0]['pts']
    comparisons = []
    for frame, packet in zip(frames, ordered):
        ticks = packet['pts']
        signed_numerator = ticks * numerator * 1_000_000_000
        source = (abs(signed_numerator) // denominator) * (-1 if signed_numerator < 0 else 1)
        relative = (ticks - first) * numerator * 1_000_000_000 // denominator
        duration = packet['duration'] * numerator * 1_000_000_000 // denominator
        comparison = {'source_ticks': ticks, 'duration_ticks': packet['duration'],
                      'time_base': [numerator, denominator], 'source_ns': source,
                      'normalized_ns': relative, 'duration_ns': duration,
                      'source_match': frame.get('source_pts_ns') == source,
                      'normalized_match': frame.get('pts_ns') == relative,
                      'duration_match': frame.get('duration_ns') == duration}
        comparisons.append(comparison)
    matched = all(c['source_match'] and c['normalized_match'] and c['duration_match'] for c in comparisons)
    return {'status': 'matched' if matched else 'mismatch', 'frames': comparisons,
            'rounding': 'signed_trunc_toward_zero; normalized_ticks_subtracted_before_floor; duration_floor',
            'duration_reference': 'encoded_packet_duration_only_no_fitted_alternate',
            'mapping_scope': 'one_video_packet_per_output_frame_assumed_and_compared_for_this_prefix_not_general_codec_proof'}


def verify_frames(payload, directory, deadline, hash_budget, remaining_bytes):
    frames = payload.get('frames')
    if not isinstance(frames, list) or not 1 <= len(frames) <= 16:
        raise base.InventoryError('prefix_frame_count')
    files = []
    used = 0
    for index, frame in enumerate(frames):
        name = f'frame-{index:02}.rgba'
        if not isinstance(frame, dict) or frame.get('file') != name:
            raise base.InventoryError('prefix_frame_name')
        width, height = frame.get('width'), frame.get('height')
        if type(width) is not int or type(height) is not int or width <= 0 or height <= 0:
            raise base.InventoryError('prefix_extent')
        size = width * height * 4
        if size > MAX_FRAME or frame.get('stride') != width * 4 or frame.get('bytes') != size:
            raise base.InventoryError('prefix_shape')
        if used + size > min(MAX_CASE, remaining_bytes):
            raise base.InventoryError('prefix_artifact_budget')
        fd = base.secure_open(directory / name)
        try:
            if os.fstat(fd).st_size != size:
                raise base.InventoryError('prefix_file_size')
            digest, identity = base.hash_fd(fd, deadline, hash_budget)
            # Independently check the actual entire RGBA file, not the helper's opaque flag.
            for offset in range(0, size, 1024 * 1024):
                base.check(deadline)
                block = os.pread(fd, min(1024 * 1024, size - offset), offset)
                if len(block) != min(1024 * 1024, size - offset) or any(a != 255 for a in block[3::4]):
                    raise base.InventoryError('prefix_raw_alpha_or_short_read')
            if base.signature(os.fstat(fd)) != identity:
                raise base.InventoryError('prefix_file_changed')
            files.append({'file': name, 'sha256': digest, 'bytes': size, 'identity': identity})
        finally:
            os.close(fd)
        used += size
    if sorted(p.name for p in directory.iterdir()) != sorted(item['file'] for item in files):
        raise base.InventoryError('unexpected_prefix_artifact')
    return files, used


def verify_cycles(payload, directory, deadline, hash_budget, remaining_bytes, oracle, frame_cap, expected_cycles=2):
    loops = payload.get('loops')
    if not isinstance(loops, list) or len(loops) != expected_cycles:
        raise base.InventoryError('actual_cycle_count')
    verified = []
    remaining = remaining_bytes
    for index, loop in enumerate(loops):
        if not isinstance(loop, dict):
            raise base.InventoryError('actual_cycle_eof_protocol')
        if loop.get('children_before_restart') != []:
            raise base.RetirementError('actual_cycle_pre_restart_retirement_unconfirmed')
        if (loop.get('directory') != f'loop-{index}'
                or loop.get('facts_file') != f'loop-{index}.frames.jsonl'
                or loop.get('actual_eof') is not True):
            raise base.InventoryError('actual_cycle_eof_protocol')
        facts_fd = base.secure_open(directory / loop['facts_file'])
        records = []
        try:
            size = os.fstat(facts_fd).st_size
            if size <= 0 or size > 2048 * 1024:
                raise base.InventoryError('cycle_fact_bytes')
            digest, identity = base.hash_fd(facts_fd, deadline, hash_budget)
            with os.fdopen(os.dup(facts_fd), 'rb') as stream:
                while True:
                    base.check(deadline)
                    line = stream.readline(1025)
                    if not line:
                        break
                    if len(line) > 1024 or not line.endswith(b'\n') or len(records) >= frame_cap:
                        raise base.InventoryError('cycle_fact_line_or_count')
                    record = json.loads(line)
                    if not isinstance(record, dict):
                        raise base.InventoryError('cycle_fact_protocol')
                    for key in ('index', 'source_pts_ns', 'pts_ns', 'duration_ns', 'width', 'height', 'stride', 'bytes'):
                        if type(record.get(key)) is not int:
                            raise base.InventoryError('cycle_fact_integer')
                    width, height = record['width'], record['height']
                    if (record['index'] != len(records) or width <= 0 or height <= 0
                            or record['stride'] != width * 4 or record['bytes'] != width * height * 4
                            or record['bytes'] > MAX_FRAME or record.get('opaque') is not True
                            or not 0 < record['duration_ns'] <= 60_000_000_000):
                        raise base.InventoryError('cycle_fact_shape')
                    if (not records and record['pts_ns'] != 0) or (records and record['pts_ns'] <= records[-1]['pts_ns']):
                        raise base.InventoryError('cycle_fact_monotonic_pts')
                    first_source = records[0]['source_pts_ns'] if records else record['source_pts_ns']
                    if abs(record['source_pts_ns'] - first_source - record['pts_ns']) > 1:
                        raise base.InventoryError('cycle_fact_source_pts')
                    rgba_hash = record.get('sha256')
                    if not isinstance(rgba_hash, str) or len(rgba_hash) != 64 or any(c not in '0123456789abcdef' for c in rgba_hash):
                        raise base.InventoryError('cycle_frame_sha256')
                    records.append(record)
            if base.signature(os.fstat(facts_fd)) != identity:
                raise base.InventoryError('cycle_facts_changed')
        finally:
            os.close(facts_fd)
        if (not records or len(records) != loop.get('frame_count')
                or loop.get('cycle_duration_ns') != records[-1]['pts_ns'] + records[-1]['duration_ns']
                or loop.get('frames') != records[:16]):
            raise base.InventoryError('actual_cycle_end_or_prefix')
        remaining -= size
        files, raw_bytes = verify_frames({'frames': records[:16]}, directory / loop['directory'], deadline, hash_budget, remaining)
        remaining -= raw_bytes
        if any(file['sha256'] != record['sha256'] for file, record in zip(files, records[:16])):
            raise base.InventoryError('cycle_prefix_stream_hash_mismatch')
        timing = compare_timing(records[:16], oracle)
        if timing['status'] != 'matched':
            raise base.InventoryError('actual_cycle_packet_timing_mismatch')
        verified.append({'frames': records, 'facts_sha256': digest, 'frame_artifacts': files,
                         'cycle_duration_ns': loop['cycle_duration_ns'], 'prefix_timing': timing})
    if expected_cycles == 2:
        if verified[0]['frames'] != verified[1]['frames'] or verified[0]['cycle_duration_ns'] != verified[1]['cycle_duration_ns']:
            raise base.InventoryError('two_actual_cycles_full_sha_pts_duration_count_mismatch')
    expected = [name for index in range(expected_cycles) for name in (f'loop-{index}', f'loop-{index}.frames.jsonl')]
    if sorted(p.name for p in directory.iterdir()) != sorted(expected):
        raise base.InventoryError('unexpected_cycle_artifact')
    return {'status': 'matched', 'loops': verified,
            'pixel_identity_scope': 'every_frame_streaming_sha256_plus_saved_prefix_crosscheck',
            'all_frame_scope': 'actual_source_pts_normalized_pts_duration_shape_count_end'}, remaining_bytes - remaining


def cycle_helper_mode(source, policy=None):
    if policy is not None:
        if source != 'hardware' or policy not in ('software', 'hardware-preferred'):
            raise base.InventoryError('production_policy_requires_two_cycle_external_reference')
        return 'software-cycles' if policy == 'software' else 'hardware-preferred-cycles'
    return 'cpu-reference' if source == 'cpu-reference' else 'hardware-cycles'


def decode_case(case, decoder_fd, ffprobe_fd, directory, deadline, frames, case_timeout,
                hash_budget, artifact_budget, *, actual_cycles=False, cycle_source=None, production_policy=None):
    result = {'case_id': case['case_id'], 'decode': 'not_run', 'integrity': 'unverified'}
    if base.TERMINAL_REASON is not None:
        return {**result, 'reason': base.TERMINAL_REASON}
    fd = None
    case_deadline = min(deadline, time.monotonic() + case_timeout)
    try:
        entry = case.get('entrypoint')
        if not base.safe_entry(entry):
            raise base.InventoryError('unsafe_entrypoint')
        records = [f for f in case['content']['files'] if f.get('path') == entry]
        if len(records) != 1 or records[0].get('status') != 'HASHED':
            raise base.InventoryError('missing_COR_hash')
        media_path = Path(case['private_path']) / entry
        fd = base.secure_open(media_path)
        before_hash, identity = base.hash_fd(fd, case_deadline, hash_budget)
        result.update(media_sha256=before_hash, identity_before=identity)
        if before_hash != records[0].get('sha256'):
            raise base.InventoryError('COR_hash_mismatch')
        oracle = packet_oracle(fd, ffprobe_fd, case_deadline)
        result['packet_oracle'] = oracle
        directory.mkdir(mode=0o700)
        available = min(2 * MAX_CASE + 4 * 1024**2 if actual_cycles else MAX_CASE, artifact_budget[0])
        if available <= 0:
            raise base.InventoryError('global_artifact_budget')
        # Reserve explicit stop/join time inside the outer case deadline.
        millis = int((case_deadline - time.monotonic() - 1.1) * 1000)
        if millis <= 0:
            raise base.InventoryError('case_budget_before_decoder')
        witness = {}
        result['supervision'] = witness
        os.lseek(fd, 0, os.SEEK_SET)
        argv = [f'/proc/self/fd/{decoder_fd}', str(directory), str(frames),
                str(min(millis, 60000 if actual_cycles else 10000)), str(available)]
        if actual_cycles:
            argv.append(cycle_helper_mode(cycle_source, production_policy))
        code, out, err = base.run_owned(argv, fd, case_deadline,
                                      (decoder_fd,), case_timeout=case_timeout, witness=witness,
                                      rss_limit=RSS_LIMIT, require_clean_exit=True)
        result['helper_exit'] = code
        result['stderr'] = err.decode('utf-8', errors='replace')
        if code != 0:
            raise base.InventoryError('prefix_helper_failed')
        payload = json.loads(out)
        if not isinstance(payload, dict):
            raise base.InventoryError('prefix_protocol')
        result['prefix'] = payload
        stop = payload.get('stop')
        error_fact = payload.get('error')
        if not isinstance(stop, dict) or (error_fact is not None and not isinstance(error_fact, dict)):
            raise base.InventoryError('prefix_protocol')
        error_fact = error_fact or {}
        if (stop.get('status') not in ('joined_child_empty', 'open_failed')
                or stop.get('children_after') != [] or error_fact.get('kind') == 'cleanup'):
            raise base.RetirementError('prefix_stop_unconfirmed')
        if payload.get('decode') == 'ok' and ('error' not in payload or payload['error'] is not None):
            raise base.InventoryError('contradictory_prefix_success')
        if payload.get('decode') != 'ok' or stop.get('status') != 'joined_child_empty':
            raise base.InventoryError('prefix_decode_failed')
        if actual_cycles:
            cycles, used = verify_cycles(payload, directory, case_deadline, hash_budget, available, oracle, frames, 1 if cycle_source == 'cpu-reference' else 2)
            result['cycles'] = cycles
        else:
            actual = payload.get('frames')
            if not isinstance(actual, list) or len(actual) > frames or (len(actual) < frames and payload.get('eof_observed') is not True):
                raise base.InventoryError('prefix_count_without_eof')
            files, used = verify_frames(payload, directory, case_deadline, hash_budget, available)
            result['frame_artifacts'] = files
            result['timing'] = compare_timing(actual, oracle)
        after_hash, after_identity = base.hash_fd(fd, case_deadline, hash_budget)
        fresh = base.secure_open(media_path)
        try:
            binding = base.signature(os.fstat(fresh))
        finally:
            os.close(fresh)
        result.update(media_sha256_after=after_hash, identity_after=after_identity)
        if after_hash != before_hash or after_identity != identity or binding != identity:
            raise base.InventoryError('media_or_path_binding_changed')
        if not actual_cycles and result['timing']['status'] != 'matched':
            raise base.InventoryError('actual_packet_timing_mismatch')
        result.update(decode='ok', integrity='verified', raw_bytes=used)
    except (OSError, ValueError, TypeError, KeyError, base.InventoryError) as error:
        if isinstance(error, base.RetirementError):
            base.terminal(str(error))
        result.update(decode='failed', reason=str(error))
    finally:
        if fd is not None:
            os.close(fd)
        # Count files even on failure so partial output never evades the global cap.
        if directory.exists():
            actual_bytes = sum(p.lstat().st_size for p in directory.rglob('*') if not p.is_dir())
            artifact_budget[0] -= actual_bytes
            result['artifact_bytes_charged'] = actual_bytes
    return result


OLD_CYCLE_SHA256 = '89651823759580913166265cb05bb2751cac5400488512d7c49c1229c4350d3d'
CYCLE_FIELDS = ('index', 'source_pts_ns', 'pts_ns', 'duration_ns', 'width', 'height', 'stride', 'bytes', 'opaque')


def read_pinned(path, expected, deadline, budget, cap=4 * 1024**2):
    if not isinstance(expected, str) or len(expected) != 64 or any(c not in '0123456789abcdef' for c in expected):
        raise base.InventoryError('explicit_reference_sha256')
    fd = base.secure_open(path)
    try:
        if not 0 < os.fstat(fd).st_size <= cap:
            raise base.InventoryError('cycle_reference_byte_cap')
        digest, identity = base.hash_fd(fd, deadline, budget)
        if digest != expected:
            raise base.InventoryError('cycle_reference_sha256')
        raw = os.pread(fd, identity[3] + 1, 0)
        if len(raw) != identity[3] or base.signature(os.fstat(fd)) != identity:
            raise base.InventoryError('cycle_reference_changed')
    finally:
        os.close(fd)
    return raw, {'path': str(path), 'sha256': expected, 'identity': identity}


def recheck_pin(pin, deadline, budget):
    fd = base.secure_open(pin['path'])
    try:
        if base.hash_fd(fd, deadline, budget) != (pin['sha256'], tuple(pin['identity'])):
            raise base.InventoryError('cycle_reference_postcheck_changed')
    finally:
        os.close(fd)


def require480(records, full_sha):
    if not isinstance(records, list) or len(records) != 480:
        raise base.InventoryError('cycle_exact480')
    for index, record in enumerate(records):
        if not isinstance(record, dict) or record.get('index') != index or record.get('opaque') is not True:
            raise base.InventoryError('cycle_reference_record')
        for field in CYCLE_FIELDS[:-1]:
            if type(record.get(field)) is not int:
                raise base.InventoryError('cycle_reference_integer')
        if (record['width'], record['height'], record['stride'], record['bytes']) != (3840, 2160, 15360, 33177600):
            raise base.InventoryError('cycle_reference_4k_shape')
        if full_sha:
            digest = record.get('sha256')
            if not isinstance(digest, str) or len(digest) != 64 or any(c not in '0123456789abcdef' for c in digest):
                raise base.InventoryError('cycle_reference_frame_sha')
    if records[-1]['pts_ns'] + records[-1]['duration_ns'] != 7999999999:
        raise base.InventoryError('cycle_reference_actual_end')


def load_cycle_facts(path, deadline, budget):
    raw, pin = read_pinned(path, OLD_CYCLE_SHA256, deadline, budget, 2 * 1024**2)
    lines = raw.splitlines(keepends=True)
    if len(lines) != 480 or any(len(line) > 1024 or not line.endswith(b'\n') for line in lines):
        raise base.InventoryError('old_cycle_bounded_lines')
    records = [json.loads(line) for line in lines]
    require480(records, False)
    return records, pin


def load_cpu_reference(path, expected, deadline, budget):
    raw, pin = read_pinned(path, expected, deadline, budget)
    receipt = json.loads(raw)
    results = receipt.get('results')
    if (receipt.get('complete') is not True or receipt.get('cycle_source') != 'cpu-reference'
            or receipt.get('denominator') != 1 or receipt.get('all_video_denominator') != 43
            or not isinstance(results, list) or len(results) != 1):
        raise base.InventoryError('cpu_reference_complete_single43')
    required_postchecks = ('references_unchanged', 'decoder_unchanged', 'ffprobe_unchanged', 'ffprobe_path_unchanged',
                           'ffmpeg_unchanged', 'self_unchanged', 'helper_unchanged', 'runner_unchanged')
    if any(receipt.get(key) is not True for key in required_postchecks):
        raise base.InventoryError('cpu_reference_postchecks')
    if receipt.get('decoder_sha256') != receipt.get('expected_decoder_sha256') or receipt.get('decoder_sha256') is None:
        raise base.InventoryError('cpu_reference_source_bound_elf')
    result = results[0]
    if (result.get('case_id') != CYCLE_4K or result.get('decode') != 'ok' or result.get('integrity') != 'verified'
            or result.get('cycle_verification', {}).get('status') != 'CPU_REFERENCE_PASS'):
        raise base.InventoryError('cpu_reference_unaccepted')
    loops = result.get('cycles', {}).get('loops')
    if not isinstance(loops, list) or len(loops) != 1:
        raise base.InventoryError('cpu_reference_one_eof')
    require480(loops[0].get('frames'), True)
    raw_loops = result.get('prefix', {}).get('loops')
    if (not isinstance(raw_loops, list) or len(raw_loops) != 1
            or raw_loops[0].get('actual_eof') is not True
            or raw_loops[0].get('frame_count') != 480
            or raw_loops[0].get('children_before_restart') != []
            or result.get('prefix', {}).get('stop', {}).get('status') != 'joined_child_empty'
            or result.get('prefix', {}).get('stop', {}).get('children_after') != []):
        raise base.InventoryError('cpu_reference_eof_or_retirement')
    return result, pin


def compare_cycle_frames(actual, expected, full_sha):
    require480(actual, True)
    require480(expected, full_sha)
    fields = (*CYCLE_FIELDS, 'sha256') if full_sha else CYCLE_FIELDS
    for index in range(480):
        for field in fields:
            if actual[index].get(field) != expected[index].get(field):
                raise base.InventoryError(f'cycle_exact_mismatch:{index}:{field}')


def verify_full_cycles(result, b3_reference, old_cycle, cpu_reference, source, *, drm_required=True):
    if result.get('decode') != 'ok' or result.get('integrity') != 'verified':
        return {'status': 'FAILED', 'reason': 'cycle_decode_or_retirement_failed'}
    loops = result.get('cycles', {}).get('loops')
    expected_count = 1 if source == 'cpu-reference' else 2
    raw_loops = result.get('prefix', {}).get('loops')
    stop = result.get('prefix', {}).get('stop', {})
    if stop.get('status') != 'joined_child_empty' or stop.get('children_after') != []:
        raise base.RetirementError('cycle_final_retirement_unconfirmed')
    if not isinstance(raw_loops, list) or len(raw_loops) != expected_count:
        raise base.InventoryError('cycle_expected_actual_eofs')
    for raw_loop in raw_loops:
        if raw_loop.get('children_before_restart') != []:
            raise base.RetirementError('cycle_restart_retirement_unconfirmed')
        if raw_loop.get('actual_eof') is not True or raw_loop.get('frame_count') != 480:
            raise base.InventoryError('cycle_actual_eof_count')
    if not isinstance(loops, list) or len(loops) != expected_count:
        raise base.InventoryError('cycle_expected_eofs')
    for loop in loops:
        compare_cycle_frames(loop['frames'], old_cycle, False)
        prefix = {'case_id': CYCLE_4K, 'decode': 'ok', 'integrity': 'verified',
                  'media_sha256': result['media_sha256'], 'prefix': {'frames': loop['frames'][:16], 'info': result['prefix']['info']},
                  'frame_artifacts': loop['frame_artifacts'], 'supervision': result.get('supervision', {})}
        quality = verify_hw16(prefix, b3_reference)
        if quality.get('mismatches') or quality.get('reason'):
            raise base.InventoryError('cycle_b3_prefix_mismatch')
        if source == 'hardware':
            if cpu_reference is None or result['media_sha256'] != cpu_reference['media_sha256']:
                raise base.InventoryError('cycle_cpu_media_identity')
            compare_cycle_frames(loop['frames'], cpu_reference['cycles']['loops'][0]['frames'], True)
            if result['prefix']['info'] != cpu_reference['prefix']['info']:
                raise base.InventoryError('cycle_cpu_info_identity')
    if source == 'cpu-reference':
        return {'status': 'CPU_REFERENCE_PASS', 'frames_compared': 480,
                'scope': 'every-frame SHA newly captured; exact old480metadata and B3prefix16 crosschecks'}
    if not drm_required:
        return {'status': 'CPU_CYCLES_QUALITY_PASS', 'frames_compared': 960,
                'scope': 'same full-frame SHA/metadata oracle; no hardware-use claim'}
    counters = result.get('supervision', {}).get('process_counters', {})
    if counters.get('incomplete_owner_overflow') is True:
        return {'status': 'UNKNOWN', 'reason': 'owner_telemetry_overflow', 'frames_compared': 960}
    owners = counters.get('owners', {})
    witnesses = [owner for owner in owners.values() if owner.get('executable') == '/usr/bin/ffmpeg'
                 and owner.get('drm', {}).get('positive_samples', 0) > 0]
    distinct = {(owner.get('pid'), owner.get('starttime_ticks')) for owner in witnesses}
    if len(witnesses) != 2 or len(distinct) != 2:
        return {'status': 'UNKNOWN', 'reason': 'two_distinct_native_owners_required', 'frames_compared': 960}
    return {'status': 'HW_CYCLES_PASS', 'frames_compared': 960, 'drm_owner_witnesses': witnesses,
            'scope': 'both480 full-frame SHA/metadata sequences exact against external accepted CPU reference'}


TRANSPORT_COUNTERS = (
    'stdout_read_attempts', 'stderr_read_attempts', 'stdout_positive_bytes', 'stderr_positive_bytes',
    'stdout_eof_reads', 'stderr_eof_reads', 'pending_partial_progress', 'pending_zero_progress',
    'frames', 'eof', 'errors', 'worker_sleep_count', 'worker_sleep_wall_ns',
    'queue_full_wait_count', 'queue_full_wait_wall_ns',
)


def transport_counters_valid(record):
    return all(type(record.get(key)) is int and 0 <= record[key] <= (1 << 64) - 1
               for key in TRANSPORT_COUNTERS)


READINESS_COUNTERS = ('readiness_wait_count', 'readiness_wait_wall_ns', 'readiness_ready',
                      'readiness_timeouts', 'readiness_interrupted', 'readiness_errors', 'readiness_empty_mask')


def qualify_wait_record(record, expected_wait):
    """Normalize validated wait accounting for the outcome checks."""
    if not transport_counters_valid(record):
        return None, 'attempt_numeric_counter_shape'
    if expected_wait not in ('polling250us', 'readiness2ms'):
        return None, 'wait_policy_expectation'
    if record.get('schema') != 'worker-transport-v2' or record.get('wait_policy') != expected_wait:
        return None, 'wait_schema_or_policy_mismatch'
    if any(type(record.get(key)) is not int or not 0 <= record[key] <= (1 << 64) - 1
           for key in READINESS_COUNTERS):
        return None, 'readiness_counter_shape'
    calls = record['readiness_wait_count']
    if (sum(record[key] for key in ('readiness_ready', 'readiness_timeouts', 'readiness_interrupted', 'readiness_errors')) != calls
            or record['readiness_empty_mask'] > calls
            or (calls == 0 and record['readiness_wait_wall_ns'] != 0)):
        return None, 'readiness_counter_contradiction'
    if expected_wait == 'polling250us':
        if any(record[key] for key in READINESS_COUNTERS):
            return None, 'polling_contains_readiness_wait'
    elif record.get('worker_sleep_count') != 0 or record.get('worker_sleep_wall_ns') != 0:
        return None, 'readiness_contains_polling_sleep'
    normalized = dict(record)
    if expected_wait == 'readiness2ms':
        # Outcome oracle compares Pending outcomes to actual waits, not specifically sleep.
        normalized['worker_sleep_count'] = calls
        normalized['worker_sleep_wall_ns'] = record['readiness_wait_wall_ns']
    return normalized, None


def transport_counter_fault(record, failed_hw=False, failure_reason=None):
    # Exact u64 producer counters; bool is not a valid numeric counter.
    if not transport_counters_valid(record):
        return 'attempt_numeric_counter_shape'
    for prefix, cap in (('stdout', 256 * 1024), ('stderr', 512)):
        attempts, count, eof = (record[prefix + suffix] for suffix in
                                ('_read_attempts', '_positive_bytes', '_eof_reads'))
        if eof > 1 or eof > attempts or count > attempts * cap:
            return 'attempt_read_counter_contradiction'
    pending = record['pending_partial_progress'] + record['pending_zero_progress']
    sleeps = record['worker_sleep_count']
    if ((sleeps == 0 and record['worker_sleep_wall_ns'] != 0) or
            (record['queue_full_wait_count'] == 0 and record['queue_full_wait_wall_ns'] != 0)):
        return 'attempt_wait_counter_contradiction'
    if record.get('reason') == 'start_error':
        return None if all(record[key] == 0 for key in TRANSPORT_COUNTERS) else 'attempt_start_error_nonzero'
    if not failed_hw:
        if (record['frames'] != 480 or record['eof'] != 1 or record['errors'] != 0
                or record['stdout_positive_bytes'] != 480 * 33177600
                or record['stdout_eof_reads'] != 1 or record['stderr_eof_reads'] != 1
                or record['stderr_positive_bytes'] == 0 or sleeps != pending):
            return 'attempt_success_counter_contradiction'
        return None
    # Counters count Decoder outcomes, not published frames. A late first Frame
    # can be discarded by the post-poll startup deadline without publication.
    if (record['frames'] > 1 or record['eof'] > 1 or record['errors'] > 1
            or record['frames'] + record['eof'] + record['errors'] > 1
            or record['stdout_positive_bytes'] > 33177600
            or record['queue_full_wait_count'] != 0):
        return 'attempt_failed_hw_counter_contradiction'
    if record['frames'] == 1 and (record['stdout_positive_bytes'] != 33177600
                                  or record['stderr_positive_bytes'] == 0):
        return 'attempt_failed_frame_byte_contradiction'
    if failure_reason == 'FirstFrameTimeout':
        # At most one postchecked Pending can miss its sleep at deadline.
        if (record['errors'] != 0 or pending - sleeps not in (0, 1)
                or (record['frames'] + record['eof'] > 0 and pending != sleeps)):
            return 'attempt_timeout_counter_contradiction'
    elif failure_reason == 'DecodeFailure':
        if record['frames'] != 0 or record['eof'] + record['errors'] != 1 or sleeps != pending:
            return 'attempt_decode_failure_counter_contradiction'
    else:
        return 'attempt_failed_reason_counter_mismatch'
    return None


def production_attempt_evidence(result, expectation, expected_wait=DEFAULT_WAIT_POLICY):
    """Associate bounded per-native attempt records; snapshots never invent owners."""
    stderr = result.get('stderr', '')
    if not isinstance(stderr, str) or len(stderr.encode('utf-8')) > 65536:
        return {'status': 'UNKNOWN', 'reason': 'attempt_stderr_bound_or_type'}
    lines = stderr.splitlines()
    records = []
    for line in lines:
        if line.startswith('WLR_VIDEO_TRANSPORT_') and not line.startswith(TRANSPORT_PREFIX):
            return {'status': 'UNKNOWN', 'reason': 'attempt_trace_version_mismatch'}
        if not line.startswith(TRANSPORT_PREFIX):
            continue
        if len(line.encode('utf-8')) > 4096 or len(records) >= 4:
            return {'status': 'UNKNOWN', 'reason': 'attempt_record_bound'}
        try:
            record = json.loads(line[len(TRANSPORT_PREFIX):])
        except (ValueError, TypeError):
            return {'status': 'UNKNOWN', 'reason': 'attempt_record_malformed'}
        if (not isinstance(record, dict) or record.get('schema') != 'worker-transport-v2'
                or record.get('overflow') is not False):
            return {'status': 'UNKNOWN', 'reason': 'attempt_record_schema_or_overflow'}
        records.append(record)
    fallback = expectation == 'software-fallback'
    if len(records) != (4 if fallback else 2):
        return {'status': 'UNKNOWN', 'reason': 'actual_attempt_records_missing_or_duplicate',
                'observed_records': len(records)}
    if any(type(record.get('helper_pid')) is not int or record['helper_pid'] <= 0 for record in records):
        return {'status': 'UNKNOWN', 'reason': 'attempt_helper_identity'}
    helper_ids = {record['helper_pid'] for record in records}
    if len(helper_ids) != 1:
        return {'status': 'UNKNOWN', 'reason': 'attempt_helper_identity'}
    counters = result.get('supervision', {}).get('process_counters', {})
    if counters.get('incomplete_owner_overflow') is True:
        return {'status': 'UNKNOWN', 'reason': 'attempt_owner_overflow'}
    owners = counters.get('owners', {})
    if not isinstance(owners, dict):
        return {'status': 'UNKNOWN', 'reason': 'attempt_owner_inventory'}
    helper_id = next(iter(helper_ids))
    helper_owners = [owner for owner in owners.values() if isinstance(owner, dict)
                     and owner.get('pid') == helper_id and owner.get('executable') not in (None, '/usr/bin/ffmpeg')]
    if len(helper_owners) != 1 or type(helper_owners[0].get('starttime_ticks')) is not int or helper_owners[0]['starttime_ticks'] <= 0:
        return {'status': 'UNKNOWN', 'reason': 'attempt_helper_not_observed'}
    associated = []
    seen = set()
    previous_last = None
    for index, record in enumerate(records):
        failed_hw = fallback and index % 2 == 0
        failure_reason = (result.get('prefix', {}).get('loops', [])[index // 2]
                          .get('backend_status', {}).get('fallback_reason')) if failed_hw else None
        normalized, fault = qualify_wait_record(record, expected_wait)
        if fault is not None:
            return {'status': 'UNKNOWN', 'reason': fault, 'records': records}
        if record['readiness_errors'] != 0:
            return {'status': 'UNKNOWN', 'reason': 'readiness_error_attempt', 'records': records}
        counter_fault = transport_counter_fault(normalized, failed_hw, failure_reason)
        if counter_fault is not None:
            return {'status': 'UNKNOWN', 'reason': counter_fault, 'records': records}
        if failed_hw and record.get('reason') == 'start_error' and record.get('native_pid') is None:
            return {'status': 'UNKNOWN', 'reason': 'startup_native_owner_not_identified',
                    'records': records}
        if (record.get('cleanup_ok') is not True or
                record.get('reason') != ('decode_error' if failed_hw else 'eof')):
            return {'status': 'UNKNOWN', 'reason': 'attempt_retirement_or_order', 'records': records}
        pid = record.get('native_pid')
        matching = [owner for owner in owners.values() if isinstance(owner, dict)
                    and owner.get('pid') == pid and owner.get('executable') == '/usr/bin/ffmpeg']
        if type(pid) is not int or pid <= 0 or len(matching) != 1 or pid in seen:
            return {'status': 'UNKNOWN', 'reason': 'attempt_native_owner_association', 'records': records}
        owner = matching[0]
        if type(owner.get('starttime_ticks')) is not int or owner['starttime_ticks'] <= 0:
            return {'status': 'UNKNOWN', 'reason': 'attempt_native_starttime'}
        first = owner.get('first', {}).get('at_monotonic')
        last = owner.get('last', {}).get('at_monotonic')
        if (type(first) not in (int, float) or type(last) not in (int, float)
                or not math.isfinite(first) or not math.isfinite(last) or first < 0 or first > last
                or (previous_last is not None and previous_last > first)):
            return {'status': 'UNKNOWN', 'reason': 'attempt_sampled_overlap_or_missing_time'}
        previous_last = last
        seen.add(pid)
        associated.append({'native_pid': pid, 'starttime_ticks': owner['starttime_ticks'],
                           'record_reason': record['reason'], 'cleanup_ok': True})
    observed_native = [owner for owner in owners.values() if isinstance(owner, dict)
                       and owner.get('executable') == '/usr/bin/ffmpeg']
    if len(observed_native) != len(associated) or {owner.get('pid') for owner in observed_native} != seen:
        return {'status': 'UNKNOWN', 'reason': 'extra_or_unassociated_native_owner'}
    return {'status': 'matched', 'actual_native_owners': associated,
            'scope': 'PID/starttime sample association plus ordered explicit stop acknowledgements; not continuous lifetime or DRM proof'}


def verify_production_policy(result, b3_reference, old_cycle, cpu_reference, policy, expectation,
                             expected_wait=DEFAULT_WAIT_POLICY):
    valid = ((policy == 'software' and expectation == 'software') or
             (policy == 'hardware-preferred' and expectation in ('hardware', 'software-fallback')))
    if not valid:
        return {'status': 'FAILED', 'reason': 'production_policy_expectation'}
    raw = result.get('prefix', {})
    wanted_policy = 'Software' if policy == 'software' else 'HardwarePreferred'
    if raw.get('production_policy') != wanted_policy:
        return {'status': 'FAILED', 'reason': 'production_helper_policy_missing_or_wrong'}
    loops = raw.get('loops')
    if not isinstance(loops, list) or len(loops) != 2:
        return {'status': 'FAILED', 'reason': 'production_policy_two_loop_statuses'}
    snapshots = []
    for loop in loops:
        snapshot = loop.get('backend_status')
        if (not isinstance(snapshot, dict) or set(snapshot) != {'backend', 'attempt', 'first_frame_published', 'fallback_reason'}
                or type(snapshot.get('attempt')) is not int or snapshot.get('first_frame_published') is not True):
            return {'status': 'FAILED', 'reason': 'production_policy_status_shape_or_uncommitted'}
        if expectation == 'software-fallback':
            valid = (snapshot['backend'] == 'Software' and snapshot['attempt'] == 2
                     and snapshot['fallback_reason'] in ('StartFailure', 'FirstFrameTimeout', 'DecodeFailure'))
        else:
            valid = (snapshot['backend'] == ('Vaapi' if expectation == 'hardware' else 'Software')
                     and snapshot['attempt'] == 1 and snapshot['fallback_reason'] is None)
        if not valid:
            return {'status': 'FAILED', 'reason': 'production_backend_expectation_not_observed',
                    'snapshot': snapshot}
        snapshots.append(snapshot)
    if raw.get('last_backend_status') != snapshots[-1]:
        return {'status': 'FAILED', 'reason': 'production_last_status_mismatch'}
    quality = verify_full_cycles(result, b3_reference, old_cycle, cpu_reference, 'hardware',
                                 drm_required=expectation == 'hardware')
    if quality.get('status') not in ('HW_CYCLES_PASS', 'CPU_CYCLES_QUALITY_PASS'):
        return {'status': quality.get('status', 'FAILED'), 'reason': 'production_quality_or_drm_unconfirmed',
                'quality': quality, 'snapshots': snapshots}
    if expectation == 'hardware':
        # A partial FD scan that happened to see DRM must not prove device use.
        witnesses = quality.get('drm_owner_witnesses', [])
        for owner in witnesses:
            drm = owner.get('drm', {})
            known_positive = any(isinstance(drm.get(edge), dict)
                and drm[edge].get('renderD128_observed') is True
                and drm[edge].get('unknown') is False and drm[edge].get('overflow') is False
                for edge in ('first', 'last'))
            if not known_positive:
                return {'status': 'UNKNOWN', 'reason': 'production_drm_scan_incomplete', 'quality': quality}
    attribution = production_attempt_evidence(result, expectation, expected_wait)
    return {'status': 'PRODUCTION_POLICY_PASS' if attribution['status'] == 'matched' else 'UNKNOWN',
            'quality': quality, 'attempt_attribution': attribution, 'snapshots': snapshots,
            'frames_compared': 960, 'hardware_use_claim': expectation == 'hardware' and attribution['status'] == 'matched',
            'scope': 'explicit public policy + complete pinned quality + attempt ownership; hardware requires independent positive DRM owners'}


HW_REFERENCE_SHA256 = '4c16284668ca701ff2d29bab7a2686500a416916cf99785d4d29b1455ea83b88'

def hw_reference(path, deadline, budget):
    fd = base.secure_open(path)
    try:
        if os.fstat(fd).st_size > 16 * 1024**2:
            raise base.InventoryError('reference_receipt_size')
        digest, identity = base.hash_fd(fd, deadline, budget)
        if digest != HW_REFERENCE_SHA256:
            raise base.InventoryError('reference_receipt_sha256')
        raw = os.pread(fd, identity[3] + 1, 0)
        if base.signature(os.fstat(fd)) != identity or len(raw) != identity[3]:
            raise base.InventoryError('reference_receipt_changed')
        receipt = json.loads(raw)
    finally:
        os.close(fd)
    results = receipt.get('results')
    if receipt.get('complete') is not True or not isinstance(results, list) or len(results) != 43:
        raise base.InventoryError('reference_complete43')
    ids = [record.get('case_id') for record in results]
    if len(set(ids)) != 43 or ids.count(CYCLE_4K) != 1:
        raise base.InventoryError('reference_unique43')
    result = results[ids.index(CYCLE_4K)]
    if result.get('decode') != 'ok' or result.get('integrity') != 'verified':
        raise base.InventoryError('reference_case_not_verified')
    return result


def verify_hw16(result, reference):
    if result.get('decode') != 'ok' or result.get('integrity') != 'verified':
        return {'status': 'FAILED', 'reason': 'hardware_decode_or_verification_failed'}
    for item in (reference, result):
        if len(item['prefix']['frames']) != 16 or len(item['frame_artifacts']) != 16:
            return {'status': 'FAILED', 'reason': 'hardware_exact16', 'frames_compared': 0}
    fields = ('source_pts_ns', 'pts_ns', 'duration_ns', 'width', 'height', 'stride', 'bytes', 'opaque')
    mismatches = []
    for index in range(16):
        for key in fields:
            if result['prefix']['frames'][index].get(key) != reference['prefix']['frames'][index].get(key):
                mismatches.append({'index': index, 'field': key})
        if result['frame_artifacts'][index]['sha256'] != reference['frame_artifacts'][index]['sha256']:
            mismatches.append({'index': index, 'field': 'rgba_sha256'})
    if result['prefix']['info'] != reference['prefix']['info']:
        mismatches.append({'field': 'info'})
    if result['media_sha256'] != reference['media_sha256']:
        mismatches.append({'field': 'media_sha256'})
    owners = result.get('supervision', {}).get('process_counters', {}).get('owners', {})
    witness = [owner for owner in owners.values() if owner.get('executable') == '/usr/bin/ffmpeg'
               and owner.get('drm', {}).get('positive_samples', 0) > 0]
    return {'status': 'FAILED' if mismatches else 'HW_PASS' if witness else 'UNKNOWN',
            'mismatches': mismatches, 'frames_compared': 16, 'drm_owner_witness': witness,
            'path': 'explicit vaapi hardware surfaces -> hwdownload; no hwupload/software-fallback substitution',
            'reference_receipt_sha256': HW_REFERENCE_SHA256}


def main(*, cycle_mode=False, diagnostic_4k=False):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--reference-receipt', required=True)
    parser.add_argument('--cycle-source', choices=('cpu-reference', 'hardware'))
    parser.add_argument('--production-policy', choices=('software', 'hardware-preferred'))
    parser.add_argument('--expect-wait-policy', choices=('polling250us', 'readiness2ms'))
    parser.add_argument('--expect-backend', choices=('software', 'hardware', 'software-fallback'))
    parser.add_argument('--expected-decoder-sha256')
    parser.add_argument('--reference-cycle-facts')
    parser.add_argument('--cpu-reference-receipt')
    parser.add_argument('--cpu-reference-sha256')
    parser.add_argument('--inventory', required=True)
    parser.add_argument('--inventory-sha256', required=True)
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--expected-video-count', type=int, required=True)
    parser.add_argument('--frames', type=int, default=2048 if cycle_mode else 16)
    parser.add_argument('--case-timeout', type=float, default=60 if cycle_mode else 10)
    parser.add_argument('--timeout', type=float, default=600)
    parser.add_argument('--max-hash-bytes', type=int, default=2 * 1024**3 if cycle_mode else 128 * 1024**3)
    parser.add_argument('--max-artifact-bytes', type=int)
    parser.add_argument('--output', required=True)
    if cycle_mode:
        parser.add_argument('--include-4k', action='store_true')
    args = parser.parse_args()
    if cycle_mode:
        if not diagnostic_4k or args.expected_video_count != 43 or args.frames != 2048 or args.case_timeout != 60 or not args.reference_cycle_facts:
            parser.error('full-cycle proof requires full43/2048/case60 and pinned old480facts')
        if (not isinstance(args.expected_decoder_sha256, str) or len(args.expected_decoder_sha256) != 64
                or any(c not in '0123456789abcdef' for c in args.expected_decoder_sha256)):
            parser.error('explicit hash of separately source-bound built CPU/HW ELF required')
        if args.cycle_source not in ('cpu-reference', 'hardware'):
            parser.error('explicit --cycle-source required')
        if args.cycle_source == 'cpu-reference' and (args.cpu_reference_receipt or args.cpu_reference_sha256 or args.timeout != 60):
            parser.error('CPU reference uses driver60; never consumes or updates external CPU reference')
        if args.cycle_source == 'hardware' and (not args.cpu_reference_receipt or not args.cpu_reference_sha256 or args.timeout != 90):
            parser.error('HW uses driver90 and explicit external accepted CPU reference plus SHA')
    elif diagnostic_4k or args.cycle_source or args.expected_video_count != 43 or args.frames != 16 or args.case_timeout != 10:
        parser.error('private HW smoke requires full43 validation; only4K/16frames/10s')
    os.environ['WLR_VIDEO_CYCLE_PROFILE'] = '1'
    if diagnostic_4k:
        if not cycle_mode or args.expected_video_count != 43 or args.case_timeout != 60 or args.frames != 2048:
            parser.error('diagnostic requires full43 COR and B2 60s/2048-frame bounds')
        os.environ['WLR_VIDEO_CYCLE_PROFILE'] = '1'
    if args.expect_wait_policy is not None and args.production_policy is None:
        parser.error('V2 wait qualification requires explicit production policy and unchanged quality/owner proof')
    if args.production_policy is not None:
        if not cycle_mode or not diagnostic_4k or args.cycle_source != 'hardware' or args.expect_backend is None:
            parser.error('production proof requires selected4K/twoEOF/externalCPU/explicit backend expectation')
        if (args.production_policy == 'software') != (args.expect_backend == 'software'):
            parser.error('software policy requires software; HardwarePreferred requires hardware or software-fallback')
        if args.expect_wait_policy is None:
            args.expect_wait_policy = DEFAULT_WAIT_POLICY
        os.environ['WLR_VIDEO_TRANSPORT_TRACE'] = '1'
    elif args.expect_backend is not None:
        parser.error('backend expectation requires explicit production policy')
    artifact_cap = (MAX_CASE if args.cycle_source == 'cpu-reference' else 2 * MAX_CASE + 4 * 1024**2) if cycle_mode else 8 * 1024**3
    if args.max_artifact_bytes is None:
        args.max_artifact_bytes = artifact_cap
    if cycle_mode and args.max_artifact_bytes > artifact_cap:
        parser.error('cycle artifacts exceed fixed CPU512MiB/HW2prefix+4MiB cap')
    if not (1 <= args.frames <= (2048 if cycle_mode else 16) and 0 < args.case_timeout <= (60 if cycle_mode else 10) and 0 < args.timeout <= 600
            and 0 < args.max_hash_bytes <= 1024**4 and 0 < args.max_artifact_bytes <= 8 * 1024**3):
        parser.error('prefix budget outside fixed caps')
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, base.cancelled)
    deadline = time.monotonic() + args.timeout
    hash_budget, artifact_budget = [args.max_hash_bytes], [args.max_artifact_bytes]
    inventory_fd = base.secure_open(args.inventory)
    try:
        size = os.fstat(inventory_fd).st_size
        if not stat.S_ISREG(os.fstat(inventory_fd).st_mode) or size > 16 * 1024**2:
            raise base.InventoryError('inventory_size')
        raw = os.pread(inventory_fd, size + 1, 0)
        if hashlib.sha256(raw).hexdigest() != args.inventory_sha256:
            raise base.InventoryError('inventory_hash_mismatch')
        cases = base.select_cases(json.loads(raw), args.expected_video_count)
        all_video_count = len(cases)
        selected = [case for case in cases if case['case_id'] == CYCLE_4K]
        if len(selected) != 1:
            raise base.InventoryError('required_hw4k_case_missing')
        cases = selected
        reference_pins = []
        reference = old_cycle = cpu_reference = None
        reference_error = None
        try:
            reference = hw_reference(args.reference_receipt, deadline, hash_budget)
            if cycle_mode:
                _, pin = read_pinned(args.reference_receipt, HW_REFERENCE_SHA256, deadline, hash_budget, 16 * 1024**2)
                reference_pins.append(pin)
                old_cycle, pin = load_cycle_facts(args.reference_cycle_facts, deadline, hash_budget)
                reference_pins.append(pin)
                if args.cycle_source == 'hardware':
                    cpu_reference, pin = load_cpu_reference(args.cpu_reference_receipt, args.cpu_reference_sha256, deadline, hash_budget)
                    reference_pins.append(pin)
        except (OSError, ValueError, TypeError, KeyError, base.InventoryError) as error:
            reference_error = str(error)
        if cycle_mode:
            ids = ((CYCLE_4K,) if diagnostic_4k else
                   ((*CYCLE_CASES, CYCLE_4K) if args.include_4k else CYCLE_CASES))
            by_id = {case['case_id']: case for case in cases}
            if any(ident not in by_id for ident in ids):
                raise base.InventoryError('required_actual_cycle_case_missing')
            cases = [by_id[ident] for ident in ids]
    finally:
        os.close(inventory_fd)
    output = Path(args.output).absolute()
    output.mkdir(parents=True, mode=0o700, exist_ok=False)
    decoder_fd = None
    ffprobe_fd = None
    decoder_hash = decoder_identity = ffprobe_hash = ffprobe_identity = None
    versions = {}
    setup_error = None
    try:
        if reference_error is not None:
            raise base.InventoryError('reference_preflight_failed:' + reference_error)
        decoder_fd = base.secure_open(args.decoder)
        ffprobe_fd = base.secure_open('/usr/bin/ffprobe')
        decoder_hash, decoder_identity = base.hash_fd(decoder_fd, deadline, hash_budget)
        if args.expected_decoder_sha256 is not None and decoder_hash != args.expected_decoder_sha256:
            raise base.InventoryError('decoder_expected_elf_hash')
        ffprobe_hash, ffprobe_identity = base.hash_fd(ffprobe_fd, deadline, hash_budget)
        for tool in ('ffprobe', 'ffmpeg'):
            tool_fd = base.secure_open('/usr/bin/' + tool)
            try:
                digest, identity = base.hash_fd(tool_fd, deadline, hash_budget)
                with open('/dev/null', 'rb') as empty:
                    code, out, err = base.run_owned([f'/proc/self/fd/{tool_fd}', '-version'], empty,
                                                  deadline, (tool_fd,), require_clean_exit=True)
                if code != 0:
                    raise base.InventoryError('tool_version_failed')
                versions[tool] = {'sha256': digest, 'identity': identity, 'version': out.decode(), 'stderr': err.decode()}
            finally:
                os.close(tool_fd)
    except (OSError, ValueError, base.InventoryError) as error:
        setup_error = str(error)
        base.terminal('tool_provenance_setup_failed:' + str(error))
    try:
        results = []
        for case in cases:
            result = decode_case(case, decoder_fd, ffprobe_fd, output / case['case_id'], deadline,
                                 args.frames, args.case_timeout, hash_budget, artifact_budget, actual_cycles=cycle_mode, cycle_source=args.cycle_source, production_policy=args.production_policy)
            if cycle_mode:
                try:
                    result['cycle_verification'] = (verify_production_policy(result, reference, old_cycle, cpu_reference, args.production_policy, args.expect_backend, args.expect_wait_policy)
                        if args.production_policy is not None else verify_full_cycles(result, reference, old_cycle, cpu_reference, args.cycle_source))
                except (ValueError, KeyError, TypeError, base.InventoryError) as error:
                    if isinstance(error, base.RetirementError):
                        base.terminal(str(error))
                    result['cycle_verification'] = {'status': 'FAILED', 'reason': str(error)}
            else:
                result['hardware_verification'] = verify_hw16(result, reference)
            results.append(result)
            (output / (case['case_id'] + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        receipt = {'schema_version': 1, 'scope': ('PRIVATE_CPU_ONE_EOF_FULL_SHA_REFERENCE' if args.cycle_source == 'cpu-reference' else 'PRIVATE_VAAPI_TWO_EOF_ALL_FRAME_SHA' if cycle_mode else 'PRIVATE_VAAPI_HW16_SMOKE_NO_FULL_CYCLE_OR_MAIN_PROMOTION'),
                   'expected_wait_policy': args.expect_wait_policy, 'inventory_sha256': args.inventory_sha256, 'case_ids': [c['case_id'] for c in cases],
                   'denominator': len(cases), 'all_video_denominator': all_video_count,
                   'hardware_reference_sha256': HW_REFERENCE_SHA256, 'cycle_source': args.cycle_source,
                   'external_reference_pins': reference_pins, 'references_unchanged': False,
                   'diagnostic_scope': ({'proof_version': 'b2-cycle-profile-v1',
                       'base_B2_denominator': 6, 'selected_diagnostic': 1,
                       'original_4k_result': 'FAIL retained; diagnostic never supersedes original',
                       'same_bounds': '60s case/2048 frames per cycle; CPU1EOF or HW2EOF; every-frame SHA adds measured work'} if diagnostic_4k else None), 'results': results, 'decoder_sha256': decoder_hash,
                   'decoder_identity': decoder_identity, 'expected_decoder_sha256': args.expected_decoder_sha256, 'ffprobe_sha256': ffprobe_hash,
                   'ffprobe_identity': ffprobe_identity, 'tools': versions,
                   'imported_helpers': [{'path': 'fixtures/video/transport_decode_inventory.py', 'sha256': _SELF_SHA256},
                                        {'path': 'fixtures/video/inventory.py', 'sha256': _HELPER_SHA256},
                                        {'path': 'tools/work_run.py', 'sha256': base._RUNNER_SHA256}],
                   'limits': vars(args), 'raw_bytes_charged': args.max_artifact_bytes - artifact_budget[0],
                   'cpu_ticks_per_second': os.sysconf('SC_CLK_TCK'),
                   'hashing_scope': 'streaming SHA over complete RGBA every frame; added workload is not clean decode-only performance',
                   'memory': {'raw_buffers_bound_bytes': 160 * 1024**2, 'sampled_tree_rss_limit_bytes': RSS_LIMIT,
                              'not_hard_rss_quota': True, 'ffmpeg_max_alloc_not_rss_limit': True},
                   'terminal_retirement_fault': base.TERMINAL_REASON, 'tool_setup_error': setup_error}
        try:
            for pin in reference_pins:
                recheck_pin(pin, deadline, hash_budget)
            receipt['references_unchanged'] = reference_error is None
            if setup_error is not None or decoder_fd is None or ffprobe_fd is None or 'ffmpeg' not in versions:
                raise base.InventoryError('tool_setup_incomplete')
            receipt['decoder_unchanged'] = base.hash_fd(decoder_fd, deadline, hash_budget) == (decoder_hash, decoder_identity)
            receipt['ffprobe_unchanged'] = base.hash_fd(ffprobe_fd, deadline, hash_budget) == (ffprobe_hash, ffprobe_identity)
            current_probe = base.secure_open('/usr/bin/ffprobe')
            try:
                receipt['ffprobe_path_unchanged'] = base.hash_fd(current_probe, deadline, hash_budget) == (ffprobe_hash, ffprobe_identity)
            finally:
                os.close(current_probe)
            current_ffmpeg = base.secure_open('/usr/bin/ffmpeg')
            try:
                receipt['ffmpeg_unchanged'] = base.hash_fd(current_ffmpeg, deadline, hash_budget) == (versions['ffmpeg']['sha256'], versions['ffmpeg']['identity'])
            finally:
                os.close(current_ffmpeg)

        except (OSError, base.InventoryError) as error:
            receipt['tool_integrity_error'] = str(error)
        try:
            receipt['self_unchanged'] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest() == _SELF_SHA256
            receipt['helper_unchanged'] = hashlib.sha256(_HELPER.read_bytes()).hexdigest() == _HELPER_SHA256
            receipt['runner_unchanged'] = hashlib.sha256(base._RUNNER_PATH.read_bytes()).hexdigest() == base._RUNNER_SHA256
        except OSError as error:
            receipt.update(self_unchanged=False, helper_unchanged=False, runner_unchanged=False, source_integrity_error=str(error))
        if args.production_policy is not None:
            receipt.update(scope='PRIVATE_PRODUCTION_POLICY_TWO_EOF_FULL_SHA',
                           production_policy=args.production_policy, expected_backend=args.expect_backend,
                           command_status_is_not_device_proof=True)
        receipt['hash_bytes_read'] = args.max_hash_bytes - hash_budget[0]
        receipt['complete'] = (receipt['references_unchanged'] is True and base.TERMINAL_REASON is None and not base.CANCELLED and
                               receipt.get('decoder_unchanged') is True and receipt.get('ffprobe_unchanged') is True and
                               receipt.get('ffmpeg_unchanged') is True and receipt.get('ffprobe_path_unchanged') is True and receipt['self_unchanged'] and receipt['helper_unchanged'] and receipt['runner_unchanged'] and
                               all(r.get('decode') == 'ok' and r.get('integrity') == 'verified' and ((r.get('cycle_verification', {}).get('status') == ('PRODUCTION_POLICY_PASS' if args.production_policy is not None else 'CPU_REFERENCE_PASS' if args.cycle_source == 'cpu-reference' else 'HW_CYCLES_PASS')) if cycle_mode else r.get('hardware_verification', {}).get('status') == 'HW_PASS') for r in results))
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)
        if ffprobe_fd is not None:
            os.close(ffprobe_fd)


if __name__ == '__main__':
    raise SystemExit(main())
