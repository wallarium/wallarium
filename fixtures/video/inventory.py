#!/usr/bin/env python3
"""Private, finite COR metadata inventory; no playback decoder loop, audio or GPU."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import selectors
import signal
import stat
import subprocess
import time

MAX_FILE = 8 * 1024**3
MAX_OUTPUT = 256 * 1024
CANCELLED = False
TERMINAL_REASON = None
# Reuse the project's Linux subreaper/pidfd retirement implementation; no tool edits.
_RUNNER_PATH = Path(__file__).resolve().parents[2] / 'tools/work_run.py'
_RUNNER_SHA256 = hashlib.sha256(_RUNNER_PATH.read_bytes()).hexdigest()
_RUNNER_SPEC = importlib.util.spec_from_file_location('video_work_run', _RUNNER_PATH)
_RUNNER = importlib.util.module_from_spec(_RUNNER_SPEC)
_RUNNER_SPEC.loader.exec_module(_RUNNER)


class InventoryError(Exception):
    pass


class RetirementError(InventoryError):
    pass


def terminal(reason):
    global TERMINAL_REASON
    if TERMINAL_REASON is None:
        TERMINAL_REASON = reason


def prepare_child_owner():
    # This sequential launcher must exclusively own its child set. Never clean
    # children that predate our operation or signal an unpinned numeric group.
    if _RUNNER.children():
        raise RetirementError('unexpected_preexisting_child')
    libc = _RUNNER.ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [_RUNNER.ctypes.c_int, *([_RUNNER.ctypes.c_ulong] * 4)]
    libc.prctl.restype = _RUNNER.ctypes.c_int
    if libc.prctl(36, 1, 0, 0, 0) != 0:
        raise RetirementError('subreaper_setup_failed')


def cancelled(_signum, _frame):
    global CANCELLED
    CANCELLED = True


def check(deadline):
    if TERMINAL_REASON is not None:
        raise RetirementError(TERMINAL_REASON)
    if CANCELLED:
        raise InventoryError('cancelled')
    if time.monotonic() >= deadline:
        raise InventoryError('global_deadline')


def secure_open(path):
    """Anchor every component, reject symlinks and dot traversal, never reopen media."""
    path = Path(os.path.abspath(path))
    directory = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.parts[1:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
            os.close(directory)
            directory = child
        return os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    finally:
        os.close(directory)


def signature(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def safe_entry(value):
    return (isinstance(value, str) and value and '\\' not in value and '\x00' not in value
            and not value.startswith('/') and all(p not in ('', '.', '..') for p in value.split('/')))


def hash_fd(fd, deadline, budget):
    before = os.fstat(fd)
    if not stat.S_ISREG(before.st_mode) or not 0 < before.st_size <= MAX_FILE:
        raise InventoryError('regular_file_size_limit')
    if before.st_size > budget[0]:
        raise InventoryError('hash_byte_budget')
    digest = hashlib.sha256()
    offset = 0
    while offset < before.st_size:
        check(deadline)
        block = os.pread(fd, min(1024 * 1024, before.st_size - offset), offset)
        if not block:
            raise InventoryError('short_read')
        offset += len(block)
        budget[0] -= len(block)
        digest.update(block)
    if signature(before) != signature(os.fstat(fd)):
        raise InventoryError('file_changed_during_hash')
    return digest.hexdigest(), signature(before)


def tree_rss(pid, ownership=None):
    """Sample helper/process descendants, including children of non-main threads.

    VmRSS sums can double-count shared pages. This is a sampled guard, not a hard
    kernel quota or a claim about peaks between observations.
    """
    # The exclusive subreaper owner also adopts descendants whose intermediate
    # parent exited while the original helper remains alive. They are no longer
    # reachable by walking only the helper root.
    pending = [pid, *_RUNNER.children()]
    seen = set()
    rss = 0
    while pending:
        current = pending.pop()
        if current in seen:
            continue
        seen.add(current)
        try:
            root = Path(f'/proc/{current}')
            identity = None
            if ownership is not None:
                try:
                    fields = (root / 'stat').read_text().rsplit(')', 1)[1].split()
                    parent = int(fields[1])
                    if parent == os.getpid() or parent in ownership:
                        identity = {'starttime_ticks': int(fields[19]), 'parent_pid': parent,
                                    'executable': os.readlink(root / 'exe')}
                except (OSError, ValueError, IndexError):
                    pass  # RSS remains measurable; attribution will be UNKNOWN.
            status = (root / 'status').read_text()
            for line in status.splitlines():
                if line.startswith('VmRSS:'):
                    rss += int(line.split()[1]) * 1024
            for task in (root / 'task').iterdir():
                try:
                    pending.extend(int(value) for value in (task / 'children').read_text().split())
                except FileNotFoundError:
                    pass
            if identity is not None:
                try:
                    final = (root / 'stat').read_text().rsplit(')', 1)[1].split()
                    if (int(final[19]) == identity['starttime_ticks']
                            and int(final[1]) == identity['parent_pid']
                            and os.readlink(root / 'exe') == identity['executable']):
                        ownership[current] = identity
                except (OSError, ValueError, IndexError):
                    pass
        except (FileNotFoundError, ProcessLookupError):
            pass
    return rss, sorted(seen)


def drm_render_witness(proc):
    """Only stat at most128 owned-client FDs; never open the DRM device."""
    match = False
    scanned = 0
    unknown = False
    overflow = False
    try:
        with os.scandir(proc / 'fd') as entries:
            for entry in entries:
                if scanned == 128:
                    overflow = True
                    break
                scanned += 1
                try:
                    info = entry.stat(follow_symlinks=True)
                    match |= (stat.S_ISCHR(info.st_mode) and os.major(info.st_rdev) == 226
                              and os.minor(info.st_rdev) == 128)
                except OSError:
                    unknown = True
    except OSError:
        unknown = True
    return {'renderD128_observed': match, 'scanned_fds': scanned,
            'unknown': unknown, 'overflow': overflow}


def sample_process_counters(pids, records, ownership):
    """Bounded sampled counters, keyed by PID plus kernel starttime (not PID alone)."""
    owners = records["owners"]
    if len(pids) > 16:
        records["incomplete_owner_overflow"] = True
    for pid in pids[:16]:
        try:
            owned = ownership.get(pid)
            if owned is None:
                records['unknown_samples'] += 1
                continue
            proc = Path(f'/proc/{pid}')
            text = (proc / 'stat').read_text()
            fields = text.rsplit(')', 1)[1].split()
            starttime = int(fields[19])
            key = f'{pid}:{starttime}'
            if key not in owners and len(owners) >= 16:
                records["incomplete_owner_overflow"] = True
                continue
            executable = os.readlink(proc / 'exe')
            if (starttime != owned['starttime_ticks'] or int(fields[1]) != owned['parent_pid']
                    or executable != owned['executable']):
                records['unknown_samples'] += 1
                continue
            io = {}
            for line in (proc / 'io').read_text().splitlines():
                name, value = line.split(':', 1)
                if name in ('rchar', 'wchar', 'read_bytes', 'write_bytes', 'syscr', 'syscw'):
                    io[name] = int(value)
            drm = drm_render_witness(proc) if executable == '/usr/bin/ffmpeg' else None
            stat_after = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
            if (int(stat_after[19]) != starttime or int(stat_after[1]) != owned['parent_pid']
                    or os.readlink(proc / "exe") != executable):
                records["unknown_samples"] += 1
                continue
            sample = {'at_monotonic': time.monotonic(), 'user_ticks': int(fields[11]),
                      'system_ticks': int(fields[12]), **io}
            if key not in owners:
                owners[key] = {'pid': pid, 'starttime_ticks': starttime,
                                'executable': executable,
                                'first': sample, 'samples': 0}
            record = owners[key]
            if record["executable"] != executable:
                records["unknown_samples"] += 1
                continue
            if drm is not None:
                if 'drm' not in record:
                    record['drm'] = {'first': drm, 'positive_samples': 0, 'samples': 0}
                record['drm']['last'] = drm
                record['drm']['samples'] += 1
                record['drm']['positive_samples'] += int(drm['renderD128_observed'])
            record['last'] = sample
            record['samples'] += 1
            record['delta'] = {name: sample[name] - record['first'][name]
                               for name in sample if name != 'at_monotonic'}
        except (OSError, ValueError, IndexError):
            records["unknown_samples"] += 1


def run_owned(argv, stdin, deadline, pass_fds=(), *, case_timeout=7, witness=None, rss_limit=None, require_clean_exit=False, output_cap=MAX_OUTPUT):
    """Bound both pipes; retire pinned leader and subreaper-adopted descendants."""
    check(deadline)
    prepare_child_owner()
    selector = selectors.DefaultSelector()
    try:
        return run_selected(argv, stdin, deadline, pass_fds, selector, case_timeout, witness, rss_limit, require_clean_exit, output_cap)
    finally:
        selector.close()


def run_selected(argv, stdin, deadline, pass_fds, selector, case_timeout, witness, rss_limit, require_clean_exit, output_cap):
    child = None
    leader_fd = None
    data = [bytearray(), bytearray()]
    previous_sample = None
    counter_sample = None
    counters = ({"owners": {}, "unknown_samples": 0, "incomplete_owner_overflow": False}
                if os.environ.get("WLR_VIDEO_CYCLE_PROFILE") == "1" else None)
    if witness is not None:
        witness.update(rss_peak_bytes=0, samples=0, max_sample_gap_seconds=0,
                       sampled_guard=True, rss_limit_bytes=rss_limit)
    try:
        child = subprocess.Popen(argv, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 pass_fds=pass_fds, start_new_session=True)
        leader_fd = os.pidfd_open(child.pid)
        for index, pipe in enumerate((child.stdout, child.stderr)):
            os.set_blocking(pipe.fileno(), False)
            selector.register(pipe, selectors.EVENT_READ, index)
        local_deadline = min(deadline, time.monotonic() + case_timeout)
        while selector.get_map() or child.poll() is None:
            check(deadline)
            if witness is not None or rss_limit is not None:
                at = time.monotonic()
                ownership = {} if counters is not None else None
                rss, pids = (tree_rss(child.pid, ownership) if ownership is not None
                             else tree_rss(child.pid))
                if witness is not None:
                    witness['rss_peak_bytes'] = max(witness['rss_peak_bytes'], rss)
                    witness['samples'] += 1
                    witness['last_tree_pids'] = pids
                    if previous_sample is not None:
                        witness['max_sample_gap_seconds'] = max(witness['max_sample_gap_seconds'], at - previous_sample)
                previous_sample = at
                if counters is not None and (counter_sample is None or at - counter_sample >= 0.1):
                    sample_process_counters(pids, counters, ownership)
                    counter_sample = at
                    if witness is not None:
                        witness['process_counters'] = counters
                        witness['counter_scope'] = 'sampled first/last, max16 PID+starttime owners, >=100ms cadence; excludes lifetime edges'
                if rss_limit is not None and rss > rss_limit:
                    raise InventoryError('sampled_tree_rss_limit')
            if time.monotonic() >= local_deadline:
                raise InventoryError('per_case_timeout')
            for key, _ in selector.select(0.01):
                block = os.read(key.fileobj.fileno(), 4096)
                if not block:
                    selector.unregister(key.fileobj)
                else:
                    data[key.data].extend(block)
                    if len(data[key.data]) > output_cap:
                        raise InventoryError('helper_output_limit')
        return child.wait(timeout=0.5), bytes(data[0]), bytes(data[1])
    except (OSError, InventoryError) as error:
        terminal("helper_supervision_failed:" + str(error))
        raise
    finally:
        if child is not None:
            failed = False
            try:
                try:
                    external_cleanup = child.poll() is None or bool(_RUNNER.children())
                    failed = require_clean_exit and external_cleanup
                    if witness is not None:
                        witness['external_cleanup_needed'] = external_cleanup
                except OSError as error:
                    failed = True
                    if witness is not None:
                        witness.update(external_cleanup_needed=True, retirement_census_error=str(error))
                if child.poll() is None and leader_fd is not None:
                    signal.pidfd_send_signal(leader_fd, signal.SIGKILL)
                try:
                    child.wait(timeout=0.5)
                except subprocess.TimeoutExpired:
                    failed = True
            except OSError:
                failed = True
            finally:
                if leader_fd is not None:
                    try:
                        os.close(leader_fd)
                    except OSError:
                        failed = True
                # Reap adopted descendants too, including setsid/double-fork escape.
                # cleanup pins each direct child with pidfd and rechecks ownership.
                try:
                    if not _RUNNER.cleanup(0):
                        failed = True
                except OSError:
                    failed = True
                for pipe in (child.stdout, child.stderr):
                    try:
                        pipe.close()
                    except OSError:
                        failed = True
            if failed:
                terminal('owned_retirement_unconfirmed')
                raise RetirementError('owned_retirement_unconfirmed')



def select_cases(inventory, expected):
    entries = inventory.get('entries')
    if not isinstance(entries, list):
        raise InventoryError('inventory_entries')
    ids = [e.get('case_id') for e in entries]
    if any(not isinstance(i, str) or len(i) != 24 or any(c not in '0123456789abcdef' for c in i) for i in ids) or len(ids) != len(set(ids)):
        raise InventoryError('duplicate_or_invalid_case_ids')
    cases = [e for e in entries if e.get('classification') == 'video']
    if len(cases) != expected or expected != 43:
        raise InventoryError('video_denominator_mismatch')
    return sorted(cases, key=lambda e: e['case_id'])


def inspect_case(case, probe_fd, deadline, budget):
    result = {'case_id': case['case_id'], 'inspection': 'not_run', 'admission': {'status': 'unknown'}}
    if TERMINAL_REASON is not None:
        return {**result, 'reason': TERMINAL_REASON, 'integrity': 'unverified'}
    fd = None
    try:
        check(deadline)
        entry = case.get('entrypoint')
        if not safe_entry(entry):
            raise InventoryError('unsafe_entrypoint')
        records = [f for f in case['content']['files'] if f.get('path') == entry]
        if len(records) != 1 or records[0].get('status') != 'HASHED':
            raise InventoryError('missing_or_ambiguous_COR_file_hash')
        path = Path(case['private_path']) / entry
        fd = secure_open(path)
        before_hash, before_identity = hash_fd(fd, deadline, budget)
        result.update(media_sha256=before_hash, identity_before=before_identity)
        if before_hash != records[0].get('sha256'):
            raise InventoryError('COR_hash_mismatch')
        os.lseek(fd, 0, os.SEEK_SET)
        code, stdout, stderr = run_owned([f'/proc/self/fd/{probe_fd}'], fd, deadline, (probe_fd,))
        result['helper_exit'] = code
        result['helper_stderr'] = stderr.decode('utf-8', errors='replace')
        if code != 0:
            raise InventoryError('helper_failed')
        payload = json.loads(stdout)
        if not isinstance(payload, dict):
            raise InventoryError('helper_protocol')
        if payload.get('kind') == 'cleanup':
            raise RetirementError('rust_cleanup_unconfirmed')
        admission = payload.get('admission')
        if not isinstance(admission, dict):
            raise InventoryError('helper_protocol')
        if payload.get('inspection') == 'ok':
            if not isinstance(payload.get('facts'), dict) or admission.get('status') not in ('admitted', 'rejected'):
                raise InventoryError('helper_protocol')
        elif payload.get('inspection') == 'failed':
            if (payload.get('kind') not in ('cancelled', 'io', 'json', 'limit', 'unsupported', 'protocol', 'timeout', 'backend')
                    or not isinstance(payload.get('reason'), str) or admission.get('status') != 'unknown'):
                raise InventoryError('helper_protocol')
        else:
            raise InventoryError('helper_protocol')
        result.update({key: value for key, value in payload.items()
                       if key in ('inspection', 'facts', 'kind', 'reason', 'admission', 'vfr_header_candidate',
                                  'timing_proof', 'inspector_version', 'demuxer_scope')})
        # Hash the SAME retained descriptor again, not a path-only stat witness.
        after_hash, after_identity = hash_fd(fd, deadline, budget)
        result.update(media_sha256_after=after_hash, identity_after=after_identity)
        if after_hash != before_hash or after_identity != before_identity:
            raise InventoryError('media_changed')
        fresh = secure_open(path)
        try:
            if signature(os.fstat(fresh)) != before_identity:
                raise InventoryError('path_binding_changed')
        finally:
            os.close(fresh)
        result['integrity'] = 'verified'
    except (OSError, ValueError, KeyError, TypeError, InventoryError) as error:
        if isinstance(error, RetirementError):
            terminal(str(error))  # Retain original cause; no further child can start.
        result.update(inspection='launcher_error', integrity='unverified', reason=str(error))
        result['admission'] = {'status': 'unknown'}
    finally:
        if fd is not None:
            os.close(fd)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--inventory', required=True)
    parser.add_argument('--inventory-sha256', required=True)
    parser.add_argument('--probe', required=True)
    parser.add_argument('--expected-video-count', type=int, required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--timeout', type=float, default=600)
    parser.add_argument('--max-hash-bytes', type=int, default=128 * 1024**3)
    args = parser.parse_args()
    if not 0 < args.timeout <= 600 or not 0 < args.max_hash_bytes <= 1024**4:
        parser.error('timeout must be <=600s and hash budget <=1TiB')
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, cancelled)
    deadline = time.monotonic() + args.timeout
    budget = [args.max_hash_bytes]
    inventory_fd = secure_open(args.inventory)
    try:
        info = os.fstat(inventory_fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > 16 * 1024**2:
            raise InventoryError('inventory_size')
        raw = os.pread(inventory_fd, info.st_size + 1, 0)
        if hashlib.sha256(raw).hexdigest() != args.inventory_sha256:
            raise InventoryError('inventory_hash_mismatch')
        if signature(info) != signature(os.fstat(inventory_fd)):
            raise InventoryError('inventory_changed')
        cases = select_cases(json.loads(raw), args.expected_video_count)
    finally:
        os.close(inventory_fd)
    output = Path(args.output)
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    probe_fd = secure_open(args.probe)
    try:
        probe_hash, probe_identity = hash_fd(probe_fd, deadline, budget)
        ffprobe_fd = secure_open('/usr/bin/ffprobe')
        try:
            ffprobe_hash, ffprobe_identity = hash_fd(ffprobe_fd, deadline, budget)
            with open('/dev/null', 'rb') as empty:
                code, version, diagnostics = run_owned([f'/proc/self/fd/{ffprobe_fd}', '-version'], empty, deadline, (ffprobe_fd,))
            if code != 0:
                raise InventoryError('ffprobe_version_failed')
        finally:
            os.close(ffprobe_fd)
        receipt = {'schema_version': 1, 'inventory_sha256': args.inventory_sha256,
                   'imported_helpers': [{'path': 'tools/work_run.py', 'sha256': _RUNNER_SHA256}],
                   'case_ids': [c['case_id'] for c in cases], 'denominator': len(cases),
                   'probe_sha256': probe_hash, 'probe_identity': probe_identity,
                   'ffprobe_sha256': ffprobe_hash, 'ffprobe_identity': ffprobe_identity,
                   'ffprobe_version': version.decode('utf-8', errors='replace'),
                   'version_stderr': diagnostics.decode('utf-8', errors='replace'),
                   'scope': 'REPORT_ONLY_FIXED_DEMUXER_WHITELIST_NO_PLAYBACK_LOOP_AUDIO_GPU',
                   'hash_byte_budget': args.max_hash_bytes, 'timeout': args.timeout}
        results = []
        for case in cases:
            result = inspect_case(case, probe_fd, deadline, budget)
            results.append(result)
            (output / (case['case_id'] + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        receipt['results'] = results
        receipt['probe_unchanged'] = False
        receipt['ffprobe_unchanged'] = False
        try:
            final_probe_hash, final_probe_identity = hash_fd(probe_fd, deadline, budget)
            receipt['probe_unchanged'] = final_probe_hash == probe_hash and final_probe_identity == probe_identity
            final_tool_fd = secure_open('/usr/bin/ffprobe')
            try:
                final_hash, final_identity = hash_fd(final_tool_fd, deadline, budget)
                receipt['ffprobe_unchanged'] = final_hash == ffprobe_hash and final_identity == ffprobe_identity
            finally:
                os.close(final_tool_fd)
        except (OSError, InventoryError) as error:
            receipt['final_tool_integrity_error'] = str(error)
        receipt['hash_bytes_read'] = args.max_hash_bytes - budget[0]
        receipt['terminal_retirement_fault'] = TERMINAL_REASON
        receipt['complete'] = (TERMINAL_REASON is None and not CANCELLED and receipt['probe_unchanged'] and receipt['ffprobe_unchanged'] and
                               all(r.get('integrity') == 'verified' for r in results))
        (output / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        return 0 if receipt['complete'] else 2
    finally:
        os.close(probe_fd)


if __name__ == '__main__':
    raise SystemExit(main())
