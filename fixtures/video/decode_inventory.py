#!/usr/bin/env python3
"""Finite CPU-only decoded prefix evidence; retained COR File, no audio/GPU/desktop."""
import argparse
import hashlib
import importlib.util
import json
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


def verify_cycles(payload, directory, deadline, hash_budget, remaining_bytes, oracle, frame_cap):
    loops = payload.get('loops')
    if not isinstance(loops, list) or len(loops) != 2:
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
        timing = compare_timing(records[:16], oracle)
        if timing['status'] != 'matched':
            raise base.InventoryError('actual_cycle_packet_timing_mismatch')
        verified.append({'frames': records, 'facts_sha256': digest, 'frame_artifacts': files,
                         'cycle_duration_ns': loop['cycle_duration_ns'], 'prefix_timing': timing})
    if verified[0]['frames'] != verified[1]['frames'] or verified[0]['cycle_duration_ns'] != verified[1]['cycle_duration_ns']:
        raise base.InventoryError('two_actual_cycles_pts_duration_count_mismatch')
    if [f['sha256'] for f in verified[0]['frame_artifacts']] != [f['sha256'] for f in verified[1]['frame_artifacts']]:
        raise base.InventoryError('saved_prefix_pixels_changed_between_cycles')
    expected = ['loop-0', 'loop-1', 'loop-0.frames.jsonl', 'loop-1.frames.jsonl']
    if sorted(p.name for p in directory.iterdir()) != sorted(expected):
        raise base.InventoryError('unexpected_cycle_artifact')
    return {'status': 'matched', 'loops': verified,
            'pixel_identity_scope': 'first_up_to_16_saved_frames_only',
            'all_frame_scope': 'actual_source_pts_normalized_pts_duration_shape_count_end'}, remaining_bytes - remaining


def decode_case(case, decoder_fd, ffprobe_fd, directory, deadline, frames, case_timeout,
                hash_budget, artifact_budget, *, actual_cycles=False):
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
            argv.append('cycles')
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
            cycles, used = verify_cycles(payload, directory, case_deadline, hash_budget, available, oracle, frames)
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


def main(*, cycle_mode=False, diagnostic_4k=False):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--inventory', required=True)
    parser.add_argument('--inventory-sha256', required=True)
    parser.add_argument('--decoder', required=True)
    parser.add_argument('--expected-video-count', type=int, required=True)
    parser.add_argument('--frames', type=int, default=2048 if cycle_mode else 16)
    parser.add_argument('--case-timeout', type=float, default=60 if cycle_mode else 10)
    parser.add_argument('--timeout', type=float, default=600)
    parser.add_argument('--max-hash-bytes', type=int, default=128 * 1024**3)
    parser.add_argument('--max-artifact-bytes', type=int, default=8 * 1024**3)
    parser.add_argument('--output', required=True)
    if cycle_mode:
        parser.add_argument('--include-4k', action='store_true')
    args = parser.parse_args()
    if diagnostic_4k:
        if not cycle_mode or args.expected_video_count != 43 or args.case_timeout != 60 or args.frames != 2048:
            parser.error('diagnostic requires full43 COR and B2 60s/2048-frame bounds')
        os.environ['WLR_VIDEO_CYCLE_PROFILE'] = '1'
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
        decoder_fd = base.secure_open(args.decoder)
        ffprobe_fd = base.secure_open('/usr/bin/ffprobe')
        decoder_hash, decoder_identity = base.hash_fd(decoder_fd, deadline, hash_budget)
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
                                 args.frames, args.case_timeout, hash_budget, artifact_budget, actual_cycles=cycle_mode)
            results.append(result)
            (output / (case['case_id'] + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        receipt = {'schema_version': 1, 'scope': ('TWO_ACTUAL_ORIGINAL_CYCLES_SAVED_PREFIX_PIXELS_ONLY' if cycle_mode else 'BOUNDED_CPU_PREFIX_NO_GPU_AUDIO_HW_NO_FULL_CYCLE_CLAIM'),
                   'inventory_sha256': args.inventory_sha256, 'case_ids': [c['case_id'] for c in cases],
                   'denominator': len(cases), 'all_video_denominator': all_video_count,
                   'diagnostic_scope': ({'proof_version': 'b2-cycle-profile-v1',
                       'base_B2_denominator': 6, 'selected_diagnostic': 1,
                       'original_4k_result': 'FAIL retained; diagnostic never supersedes original',
                       'same_bounds': '60s case/2048 frames per cycle/2 cycles'} if diagnostic_4k else None), 'results': results, 'decoder_sha256': decoder_hash,
                   'decoder_identity': decoder_identity, 'ffprobe_sha256': ffprobe_hash,
                   'ffprobe_identity': ffprobe_identity, 'tools': versions,
                   'imported_helpers': [{'path': 'fixtures/video/decode_inventory.py', 'sha256': _SELF_SHA256},
                                        {'path': 'fixtures/video/inventory.py', 'sha256': _HELPER_SHA256},
                                        {'path': 'tools/work_run.py', 'sha256': base._RUNNER_SHA256}],
                   'limits': vars(args), 'raw_bytes_charged': args.max_artifact_bytes - artifact_budget[0],
                   'memory': {'raw_buffers_bound_bytes': 160 * 1024**2, 'sampled_tree_rss_limit_bytes': RSS_LIMIT,
                              'not_hard_rss_quota': True, 'ffmpeg_max_alloc_not_rss_limit': True},
                   'terminal_retirement_fault': base.TERMINAL_REASON, 'tool_setup_error': setup_error}
        try:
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
        receipt['hash_bytes_read'] = args.max_hash_bytes - hash_budget[0]
        receipt['complete'] = (base.TERMINAL_REASON is None and not base.CANCELLED and
                               receipt.get('decoder_unchanged') is True and receipt.get('ffprobe_unchanged') is True and
                               receipt.get('ffmpeg_unchanged') is True and receipt.get('ffprobe_path_unchanged') is True and receipt['self_unchanged'] and receipt['helper_unchanged'] and receipt['runner_unchanged'] and
                               all(r.get('decode') == 'ok' and r.get('integrity') == 'verified' for r in results))
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        if decoder_fd is not None:
            os.close(decoder_fd)
        if ffprobe_fd is not None:
            os.close(ffprobe_fd)


if __name__ == '__main__':
    raise SystemExit(main())
