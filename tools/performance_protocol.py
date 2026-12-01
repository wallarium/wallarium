#!/usr/bin/python3
"""CR-10 frozen schedules and read-only observations of benchmark sessions.

seal PLAN OUTPUT fixes the schedule. observe never launches or signals a process.
The runner uses work_run.py perf and is responsible for shutting down native processes.
Resource collection alone is not a CR-10 verdict.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path, PurePosixPath
import signal
import statistics
import time

from performance import drm_clients
from work_run import atomic_json

SCHEMA = 2
MAX_JSON = 4 * 1024 * 1024
MAX_SAMPLE = 256 * 1024
MAX_RUN = 64 * 1024 * 1024
MAX_PROCESSES = 4096
MAX_GROUPS = 128
WARMUP = 30
MEASURE = 120
REQUIRED_NATIVE = ('first_valid_frame_latency', 'achieved_cadence', 'frame_p50',
                   'frame_p95', 'frame_p99', 'missed_deadlines', 'idle_wakeups')


def read_text(path, limit=MAX_JSON):
    with Path(path).open('rb') as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f'input exceeds {limit} bytes: {path}')
    return data.decode('utf-8')


def load_json(path, limit=MAX_JSON):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f'duplicate JSON key: {key}')
            result[key] = value
        return result
    return json.loads(read_text(path, limit), object_pairs_hook=unique,
                      parse_constant=lambda value: (_ for _ in ()).throw(ValueError(value)))


def digest(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def sha(value):
    if not isinstance(value, str) or len(value) != 64 or any(c not in '0123456789abcdef' for c in value):
        raise ValueError('expected lowercase SHA256')
    return value


def write_json(path, value):
    with Path(path).open('x') as stream:
        json.dump(value, stream, indent=2, allow_nan=False)
        stream.write('\n')


def write_run(path, record):
    """Same explicit cap as the reporter; raw samples remain in their own file."""
    size = len((json.dumps(record, indent=2, allow_nan=False) + '\n').encode('utf-8'))
    if size > MAX_RUN:
        record['status'] = 'failed'
        record['failure'] = f'derived run receipt exceeds {MAX_RUN} byte cap; raw samples retained'
        record['resources'] = unknown('oversized derived summary omitted; see hash-bound samples.jsonl')
        if len((json.dumps(record, indent=2, allow_nan=False) + '\n').encode('utf-8')) > MAX_RUN:
            raise ValueError('failed run metadata exceeds receipt cap')
        atomic_json(path, record)
        raise ValueError(record['failure'])
    atomic_json(path, record)


def reference(value):
    """Bind existing evidence, without interpreting a filename as acceptance."""
    if not isinstance(value, dict) or digest(value['path']) != sha(value['sha256']):
        raise ValueError('evidence reference hash mismatch')


def schedule(plan):
    rows = []
    for workload in plan['workloads']:
        orders = ['A', 'A', 'A'] if plan['mode'] == 'AA' else ['AB', 'BA', 'AB', 'BA', 'AB']
        for pair, order in enumerate(orders, 1):
            for position, slot in enumerate(order, 1):
                rows.append({'run_id': f'{workload["id"]}-{pair}-{position}-{slot}',
                             'workload': workload['id'], 'pair': pair, 'slot': slot})
    return rows


def validate_plan(plan, check_evidence=True):
    if plan['schema'] != SCHEMA or plan['mode'] not in ('AA', 'AB'):
        raise ValueError('expected schema2 AA/AB plan')
    if plan['warmup_seconds'] != WARMUP or plan['measure_seconds'] != MEASURE:
        raise ValueError('CR-10 requires 30s warmup and 120s measurement')
    workloads = plan['workloads']
    if len(workloads) != 3 or {w['kind'] for w in workloads} != {'scene', 'video', 'web'}:
        raise ValueError('one representative Scene, Video and Web required')
    ids = [w['id'] for w in workloads]
    if len(set(ids)) != 3 or any(not isinstance(i, str) or not i or len(i) > 80
                               or any(c not in 'abcdefghijklmnopqrstuvwxyz0123456789-_' for c in i) for i in ids):
        raise ValueError('workload IDs must be distinct simple names')
    for workload in workloads:
        for key in ('asset_closure_sha256', 'configuration_sha256'):
            sha(workload[key])
        if workload.get('quality') is not None and check_evidence:
            reference(workload['quality'])
    for artifact in plan['artifacts'].values():
        for key in ('source_manifest_sha256', 'engine_sha256'):
            sha(artifact[key])
        if artifact.get('helper_sha256') is not None:
            sha(artifact['helper_sha256'])
    if set(plan['artifacts']) != ({'A'} if plan['mode'] == 'AA' else {'A', 'B'}):
        raise ValueError('artifact slots do not match mode')
    if plan['mode'] == 'AB':
        for key in ('aa_calibration', 'budgets'):
            evidence = plan[key]
            if evidence.get('accepted_by') != 'root':
                raise ValueError(f'{key} requires explicit root acceptance')
            if check_evidence:
                reference(evidence)
    if plan.get('schedule') != schedule(plan):
        raise ValueError('schedule differs from predeclared complete protocol')
    return plan


def group_path(value):
    path = PurePosixPath(value)
    if not path.is_absolute() or '..' in path.parts or str(path) != value or value == '/':
        raise ValueError('noncanonical cgroup path')
    return path


def within(path, root):
    return path == root or path.startswith(root + '/')


def validate_owner(owner):
    if type(owner['pid']) is not int or owner['pid'] <= 0 or type(owner['starttime']) is not int or owner['starttime'] <= 0:
        raise ValueError('positive PID/starttime required')
    if not isinstance(owner['boot_id'], str) or not owner['boot_id']:
        raise ValueError('boot identity required')
    groups = owner['cgroups']
    if len(groups) > MAX_GROUPS:
        raise ValueError('too many owned cgroups')
    for group in groups:
        path = group_path(group['path'])
        if not path.name.endswith('.scope') or group.get('dedicated') is not True:
            raise ValueError('ENV must explicitly authorize a dedicated scope')
        if group.get('recursive') is not True or group.get('role') not in ('engine', 'cef', 'decoder'):
            raise ValueError('explicit owned containment/role required')
        if type(group['dev']) is not int or type(group['ino']) is not int:
            raise ValueError('exact cgroup device/inode required')
    paths = [g['path'] for g in groups]
    if any(within(a, b) for i, a in enumerate(paths) for j, b in enumerate(paths) if i != j):
        raise ValueError('overlapping owned scopes would double count')
    if type(owner['full_owner_coverage']) is not bool:
        raise ValueError('explicit coverage assertion required')
    reference(owner['ownership_receipt'])
    sha(owner['plan_sha256'])
    if not isinstance(owner['run_id'], str) or not owner['run_id']:
        raise ValueError('ownership must bind a specific planned run')
    return owner


def fields(path):
    return {key: int(value) for key, value in (line.split() for line in read_text(path).splitlines())}


def clock_domain():
    """Observe this reader's actual kernel clock domain, not an operator label."""
    info = time.get_clock_info('monotonic')
    if info.implementation != 'clock_gettime(CLOCK_MONOTONIC)' or not info.monotonic or info.adjustable:
        raise ValueError('Linux CLOCK_MONOTONIC domain not verified')
    namespace = Path('/proc/self/ns/time').stat()
    return {'clock': 'CLOCK_MONOTONIC',
            'boot_id': read_text('/proc/sys/kernel/random/boot_id', 64).strip(),
            'namespace_dev': namespace.st_dev, 'namespace_ino': namespace.st_ino,
            'namespace_offsets': read_text('/proc/self/timens_offsets', 4096).splitlines()}


def verify_chronology(run, boot_id, previous=None):
    """Validate actual intervals in their predeclared order; never sort by time."""
    domain = run.get('clock_domain')
    if not isinstance(domain, dict) or domain.get('clock') != 'CLOCK_MONOTONIC' or domain.get('boot_id') != boot_id:
        raise ValueError('run clock domain not verified')
    if any(type(domain.get(k)) is not int or domain[k] < 0 for k in ('namespace_dev', 'namespace_ino')):
        raise ValueError('run time namespace identity missing')
    if not isinstance(domain.get('namespace_offsets'), list) or not domain['namespace_offsets']:
        raise ValueError('run time namespace offsets missing')
    window = run['window']
    points = [run['warmup_started'], window['start_read_begin'], window['start_read_end'],
              window['end_read_begin'], window['end_read_end']]
    if any(type(p) not in (int, float) or not math.isfinite(p) or p < 0 for p in points):
        raise ValueError('invalid chronology timestamps')
    warmup, start_begin, start_end, end_begin, end_end = points
    if not warmup <= start_begin <= start_end < end_begin <= end_end:
        raise ValueError('run chronology reversed or overlapping endpoints')
    if start_begin - warmup != window['warmup_seconds'] or start_begin - warmup < WARMUP:
        raise ValueError('warmup chronology does not match endpoints')
    if end_begin - start_end < MEASURE:
        raise ValueError('conservative counter span shorter than declared 120 seconds')
    if previous is not None:
        if previous['domain'] != domain:
            raise ValueError('runs do not share one verified clock domain')
        if warmup <= previous['end']:
            raise ValueError('actual run chronology overlaps or reverses predeclared schedule')
    return {'domain': domain, 'end': end_end}


def limited_entries(path, limit=MAX_PROCESSES):
    entries = []
    for entry in path.iterdir():
        if len(entries) >= limit:
            raise ValueError('directory observation limit')
        entries.append(entry)
    return sorted(entries)


class Collector:
    def __init__(self, owner, proc=Path('/proc'), cgroup=Path('/sys/fs/cgroup')):
        self.owner, self.proc, self.cgroup = owner, proc, cgroup
        self.retained = {}

    def process(self, pid):
        began = time.monotonic()
        base = self.proc / str(pid)
        before = read_text(base / 'stat').rsplit(') ', 1)[1].split()
        if before[0] in ('Z', 'X') or base.stat().st_uid != os.getuid():
            raise ValueError('dead or foreign process')
        status = {}
        for line in read_text(base / 'status').splitlines():
            key, _, value = line.partition(':')
            if key in ('voluntary_ctxt_switches', 'nonvoluntary_ctxt_switches'):
                status[key] = int(value.strip())
        memory = {}
        errors = []
        try:
            for line in read_text(base / 'smaps_rollup').splitlines():
                key, _, value = line.partition(':')
                if key in ('Rss', 'Pss'):
                    memory[key.lower() + '_kib'] = int(value.split()[0])
        except (OSError, ValueError) as error:
            errors.append({'field': 'memory', 'error': str(error)})
        groups = [line[3:] for line in read_text(base / 'cgroup').splitlines() if line.startswith('0::')]
        if len(groups) != 1:
            raise ValueError('unified cgroup identity unavailable')
        group_path(groups[0])
        children = set()
        for task in limited_entries(base / 'task'):
            try:
                children.update(map(int, read_text(task / 'children').split()))
            except (OSError, ValueError) as error:
                errors.append({'field': 'children', 'error': str(error)})
            if len(children) > MAX_PROCESSES:
                raise ValueError('process child limit')
        records = []
        fd_bytes = 0
        for path in limited_entries(base / 'fdinfo'):
            try:
                record = read_text(path, 64 * 1024)
                fd_bytes += len(record.encode('utf-8'))
                if fd_bytes > MAX_SAMPLE:
                    raise ValueError('fdinfo observation limit')
                records.append(record)
            except OSError as error:
                errors.append({'field': 'drm', 'error': str(error)})
        after = read_text(base / 'stat').rsplit(') ', 1)[1].split()
        if before[19] != after[19] or after[0] in ('Z', 'X'):
            raise ValueError('process identity changed during sample')
        return {'pid': pid, 'starttime': int(before[19]), 'ppid': int(before[1]),
                'read_begin': began, 'read_end': time.monotonic(),
                'cpu_ticks': int(before[11]) + int(before[12]), **memory, **status,
                'cgroup': groups[0], 'children': sorted(children), 'drm': drm_clients(records),
                'errors': errors}

    def scope(self, group):
        base = self.cgroup / group['path'].lstrip('/')
        before = base.stat()
        if (before.st_dev, before.st_ino) != (group['dev'], group['ino']):
            raise ValueError('owned cgroup identity changed')
        directories = [base]
        members = set()
        for directory in directories:
            if len(directories) > MAX_GROUPS:
                raise ValueError('cgroup containment limit')
            members.update(map(int, read_text(directory / 'cgroup.procs').split()))
            directories.extend(p for p in limited_entries(directory) if p.is_dir() and not p.is_symlink())
        if len(members) > MAX_PROCESSES:
            raise ValueError('cgroup process limit')
        result = {'path': group['path'], 'dev': before.st_dev, 'ino': before.st_ino,
                  'cpu': fields(base / 'cpu.stat'), 'members': sorted(members), 'optional': {}}
        for name in ('memory.current', 'memory.peak', 'memory.events', 'cpu.pressure', 'memory.pressure', 'io.pressure'):
            try:
                result['optional'][name] = read_text(base / name)
            except OSError as error:
                result['optional'][name] = {'unknown': str(error)}
        after = base.stat()
        if (after.st_dev, after.st_ino) != (before.st_dev, before.st_ino):
            raise ValueError('owned cgroup identity changed during sample')
        return result

    def sample(self):
        began = time.monotonic()
        result = {'read_begin': began, 'processes': {}, 'cgroups': {}, 'errors': []}
        if read_text(self.proc / 'sys/kernel/random/boot_id', 64).strip() != self.owner['boot_id']:
            raise ValueError('boot identity changed')
        todo = {self.owner['pid'], *self.retained}
        for group in self.owner['cgroups']:
            try:
                record = self.scope(group)
                result['cgroups'][group['path']] = record
                todo.update(record['members'])
            except (OSError, ValueError) as error:
                result['errors'].append({'scope': group['path'], 'error': str(error)})
        visited = set()
        while todo:
            pid = min(todo)
            todo.remove(pid)
            if pid in visited:
                continue
            if len(visited) >= MAX_PROCESSES:
                raise ValueError('process containment limit')
            visited.add(pid)
            try:
                record = self.process(pid)
                expected = self.owner['starttime'] if pid == self.owner['pid'] else self.retained.get(pid)
                if expected is not None and expected != record['starttime']:
                    raise ValueError('pinned process identity changed')
                self.retained[pid] = record['starttime']
                result['processes'][f'{pid}:{record["starttime"]}'] = record
                result['errors'].extend({'pid': pid, **error} for error in record.get('errors', []))
                todo.update(set(record['children']) - visited)
            except (OSError, ValueError) as error:
                if pid == self.owner['pid']:
                    raise ValueError(f'root observation failed: {error}') from error
                result['errors'].append({'pid': pid, 'error': str(error)})
                self.retained.pop(pid, None)
        result['read_end'] = time.monotonic()
        return result


def unknown(reason):
    return {'status': 'UNKNOWN', 'reason': reason}


def measured(value, **metadata):
    return {'status': 'MEASURED', 'value': value, **metadata}


def resource_summary(samples, owner, ticks):
    if len(samples) < 2 or ticks <= 0:
        raise ValueError('two samples and positive clock tick rate required')
    if any(not math.isfinite(s['read_begin']) or not math.isfinite(s['read_end'])
           or s['read_end'] < s['read_begin'] for s in samples):
        raise ValueError('invalid read brackets')
    if any(b['read_begin'] <= a['read_end'] for a, b in zip(samples, samples[1:])):
        raise ValueError('sample brackets overlap or time moved backwards')
    elapsed = samples[-1]['read_begin'] - samples[0]['read_begin']
    span_low = samples[-1]['read_begin'] - samples[0]['read_end']
    span_high = samples[-1]['read_end'] - samples[0]['read_begin']
    errors = [error for s in samples for error in s['errors']]
    paths = {g['path'] for g in owner['cgroups']}
    expected_identity = {g['path']: (g['dev'], g['ino']) for g in owner['cgroups']}
    coverage = owner['full_owner_coverage'] and bool(paths)
    for sample in samples:
        coverage &= set(sample['cgroups']) == paths
        coverage &= all(any(within(p['cgroup'], g) for g in paths) for p in sample['processes'].values())
    group_cpu = 0
    group_error = None
    for path in paths:
        try:
            records = [s['cgroups'][path] for s in samples]
            if {(r['dev'], r['ino']) for r in records} != {expected_identity[path]}:
                raise ValueError('cgroup identity changed')
            values = [r['cpu']['usage_usec'] for r in records]
            if any(type(v) is not int or v < 0 for v in values) or any(b < a for a, b in zip(values, values[1:])):
                raise ValueError('cgroup CPU counter reset')
            group_cpu += (values[-1] - values[0]) / 1e6
        except (KeyError, ValueError) as error:
            group_error = str(error)
    process_ticks = 0
    gaps = bool(errors)
    for a, b in zip(samples, samples[1:]):
        old, new = a['processes'], b['processes']
        gaps |= set(old) != set(new)
        for key in old.keys() & new.keys():
            delta = new[key]['cpu_ticks'] - old[key]['cpu_ticks']
            if delta < 0:
                raise ValueError('process CPU counter reset')
            process_ticks += delta
    if any(p['cpu_ticks'] < 0 for s in samples for p in s['processes'].values()):
        raise ValueError('negative process CPU counter')
    result = {'elapsed_seconds': elapsed, 'sample_count': len(samples), 'errors': errors,
              'endpoint_span_bounds_seconds': [span_low, span_high],
              'tree_cpu_seconds': measured(group_cpu, basis='dedicated_cgroup_cumulative',
                                           coverage='ENV asserted full ownership; sampled containment checked')
              if coverage and group_error is None else unknown(group_error or 'full dedicated cgroup coverage unavailable'),
              'observed_process_cpu_seconds': measured(process_ticks / ticks, gaps=gaps,
                  limitation='sum of surviving adjacent identity deltas; unseen children and exit tails excluded'),
              'sampled_tree_rss_mib': [], 'sampled_tree_pss_mib': [], 'drm': []}
    result['tree_cpu_core_percent'] = (
        measured(100 * group_cpu / elapsed,
                 read_bracket_bounds=[100 * group_cpu / span_high, 100 * group_cpu / span_low])
        if coverage and group_error is None and span_low > 0 else unknown('complete cumulative CPU/span unavailable'))
    for sample in samples:
        for field in ('rss', 'pss'):
            values = [p.get(field + '_kib') for p in sample['processes'].values()]
            result[f'sampled_tree_{field}_mib'].append(
                sum(values) / 1024 if values and all(v is not None for v in values) else None)
        clients = {}
        conflicting = []
        for process in sample['processes'].values():
            for key, value in process['drm'].items():
                if key in clients and clients[key] != value:
                    conflicting.append(key)
                clients[key] = value
        result['drm'].append({'clients': clients, 'conflicting_clients': sorted(set(conflicting)),
                              'note': 'globally deduplicated device/client IDs; conflicts forbid aggregate deltas'})
    result['memory_note'] = 'sampled observed process sums, not continuous peak or cgroup charge; errors mean incomplete'
    result['memory_coverage'] = unknown('sampled memberships can miss short-lived processes; see per-sample errors')
    result['gpu_total'] = unknown('sampled DRM clients alone do not guarantee final counters for exited clients or ownership coverage')
    result['memory_charge_note'] = 'memory.current/peak include cgroup-charged page cache; not RSS/PSS and never added to them'
    result['cgroup_charge'] = [{p: g['optional'] for p, g in s['cgroups'].items()} for s in samples]
    return result


def observe(plan_path, run_id, owner_path, directory):
    plan_hash, owner_hash = digest(plan_path), digest(owner_path)
    plan = validate_plan(load_json(plan_path))
    row = next((r for r in plan['schedule'] if r['run_id'] == run_id), None)
    if row is None:
        raise ValueError('run is not in sealed schedule')
    owner = validate_owner(load_json(owner_path))
    if owner['plan_sha256'] != plan_hash or owner['run_id'] != run_id:
        raise ValueError('ownership is not bound to this plan/run')
    directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    write_json(directory / 'owner.json', owner)
    record = {'schema': SCHEMA, **row, 'plan_sha256': plan_hash, 'owner_sha256': owner_hash,
              'status': 'failed', 'native_metrics': {k: unknown('measurement-aligned native observer absent') for k in REQUIRED_NATIVE},
              'identity_loss': unknown('native identity/loss packet absent'),
              'native_window': unknown('no measurement-aligned native endpoints'),
              'web_window': unknown('no measurement-aligned Web endpoints')}
    write_run(directory / 'run.json', {**record, 'status': 'running'})
    samples = []
    previous_term = signal.getsignal(signal.SIGTERM)

    def terminated(_number, _frame):
        raise InterruptedError('observer terminated; ENV retains session ownership')

    signal.signal(signal.SIGTERM, terminated)
    try:
        collector = Collector(owner)
        collector.sample()  # Validate identity before waiting; not a measurement endpoint.
        record['clock_domain'] = clock_domain()
        if record['clock_domain']['boot_id'] != owner['boot_id']:
            raise ValueError('observer clock boot differs from owned session')
        if digest(Path('/proc') / str(owner['pid']) / 'exe') != plan['artifacts'][row['slot']]['engine_sha256']:
            raise ValueError('running engine ELF differs from frozen artifact')
        record['warmup_started'] = time.monotonic()
        deadline = record['warmup_started'] + WARMUP
        time.sleep(max(0, deadline - time.monotonic()))
        with (directory / 'samples.jsonl').open('x') as stream:
            for step in range(MEASURE + 1):
                if step:
                    time.sleep(max(0, target + step - time.monotonic()))
                sample = collector.sample()
                encoded = json.dumps(sample, allow_nan=False)
                if len(encoded.encode('utf-8')) > MAX_SAMPLE:
                    raise ValueError('sample exceeds bounded encoded size')
                if not samples:
                    # Every counter in the first sample was read by this time.
                    # The final bracket must start at least120s after that bound.
                    target = sample['read_end']
                samples.append(sample)
                stream.write(encoded + '\n')
                stream.flush()
        if digest(plan_path) != plan_hash or digest(owner_path) != owner_hash:
            raise ValueError('plan/ownership input changed during collection')
        if digest(Path('/proc') / str(owner['pid']) / 'exe') != plan['artifacts'][row['slot']]['engine_sha256']:
            raise ValueError('running engine ELF changed after measurement')
        if clock_domain() != record['clock_domain']:
            raise ValueError('observer clock domain changed during collection')
        record['resources'] = resource_summary(samples, owner, os.sysconf('SC_CLK_TCK'))
        record['window'] = {'start_read_begin': samples[0]['read_begin'], 'start_read_end': samples[0]['read_end'],
                            'end_read_begin': samples[-1]['read_begin'], 'end_read_end': samples[-1]['read_end'],
                            'warmup_seconds': samples[0]['read_begin'] - record['warmup_started']}
        if record['resources']['endpoint_span_bounds_seconds'][0] < MEASURE:
            raise ValueError('measurement interval shorter than declared 120 seconds')
        verify_chronology(record, owner['boot_id'])
        record['status'] = 'completed'
    except BaseException as error:
        record['failure'] = f'{type(error).__name__}: {error}'
        raise
    finally:
        record['samples_collected'] = len(samples)
        if (directory / 'samples.jsonl').exists():
            record['samples_sha256'] = digest(directory / 'samples.jsonl')
        record['owner_copy_sha256'] = digest(directory / 'owner.json')
        record['clk_tck'] = os.sysconf('SC_CLK_TCK')
        try:
            write_run(directory / 'run.json', record)
        finally:
            signal.signal(signal.SIGTERM, previous_term)
    return record


def series_report(directory):
    plan_path = directory / 'plan.json'
    plan = validate_plan(load_json(plan_path))
    plan_hash = digest(plan_path)
    rows = []
    roots = set()
    chronology = None
    for expected in plan['schedule']:
        path = directory / expected['run_id'] / 'run.json'
        if not path.exists():
            rows.append({**expected, 'status': 'NOT_RUN'})
            continue
        run = load_json(path, MAX_RUN)
        if run.get('plan_sha256') != plan_hash or any(run.get(k) != v for k, v in expected.items()):
            raise ValueError('run provenance/schedule mismatch')
        if run['status'] == 'completed':
            owner_path = path.parent / 'owner.json'
            samples_path = path.parent / 'samples.jsonl'
            if digest(owner_path) != run['owner_copy_sha256'] or digest(samples_path) != run['samples_sha256']:
                raise ValueError('observation inputs changed after collection')
            owner = validate_owner(load_json(owner_path))
            if owner['plan_sha256'] != plan_hash or owner['run_id'] != expected['run_id']:
                raise ValueError('owner provenance mismatch')
            root = (owner['boot_id'], owner['pid'], owner['starttime'])
            if root in roots:
                raise ValueError('planned replication reused the same native process instance')
            roots.add(root)
            # Read line-by-line; the complete process tree series may exceed a JSON input cap.
            with samples_path.open() as stream:
                samples = []
                for line in stream:
                    if len(samples) > MEASURE or len(line.encode('utf-8')) > MAX_SAMPLE + 1:
                        raise ValueError('sample series exceeds declared limits')
                    samples.append(json.loads(line))
            resources = resource_summary(samples, owner, run['clk_tck'])
            if len(samples) != MEASURE + 1 or resources['endpoint_span_bounds_seconds'][0] < MEASURE:
                raise ValueError('incomplete measurement span')
            window = run['window']
            endpoints = {'start_read_begin': samples[0]['read_begin'], 'start_read_end': samples[0]['read_end'],
                         'end_read_begin': samples[-1]['read_begin'], 'end_read_end': samples[-1]['read_end']}
            if window['warmup_seconds'] < WARMUP or any(window[k] != v for k, v in endpoints.items()):
                raise ValueError('measurement endpoint mismatch')
            if resources != run['resources']:
                raise ValueError('resource summary differs from original samples')
            chronology = verify_chronology(run, owner['boot_id'], chronology)
        rows.append(run)
    complete = all(r['status'] == 'completed' for r in rows)
    quality = all(w.get('quality') is not None for w in plan['workloads'])
    native = all(all(r.get('native_metrics', {}).get(k, {}).get('status') == 'MEASURED' for k in REQUIRED_NATIVE)
                 and r.get('identity_loss', {}).get('status') == 'MEASURED'
                 and r.get('native_window', {}).get('status') == 'MEASURED' for r in rows)
    comparisons = []
    for workload in plan['workloads']:
        selected = [r for r in rows if r['workload'] == workload['id']]
        values = []
        for run in selected:
            cpu = run.get('resources', {}).get('tree_cpu_core_percent', {})
            values.append(cpu.get('value') if run['status'] == 'completed' and cpu.get('status') == 'MEASURED' else None)
        item = {'workload': workload['id'], 'cpu_core_percent_by_planned_run': values}
        if all(v is not None for v in values):
            if plan['mode'] == 'AA':
                middle = statistics.median(values)
                item['calibration'] = {'median': middle, 'min': min(values), 'max': max(values),
                                       'range_over_median': (max(values) - min(values)) / middle if middle else None}
            else:
                pairs = []
                for pair in range(1, 6):
                    by_slot = {r['slot']: value for r, value in zip(selected, values) if r['pair'] == pair}
                    a, b = by_slot['A'], by_slot['B']
                    pairs.append({'pair': pair, 'B_minus_A': b - a, 'B_over_A': b / a if a else None})
                item['paired_cpu_core_percent'] = pairs
        comparisons.append(item)
    return {'schema': SCHEMA, 'mode': plan['mode'], 'plan_sha256': plan_hash,
            'collection_status': 'COMPLETE' if complete else 'INCOMPLETE',
            'CR10': 'UNKNOWN', 'quality_evidence_present': quality, 'native_metrics_present': native,
            'runs': rows, 'comparisons': comparisons,
            'limitations': ['Three A/A repetitions or five A/B pairs are small samples; no automatic budget acceptance or speedup verdict.',
                            'Resource observations do not establish quality, scanout cadence, first valid image or idle wakeups.',
                            'ENV launch/retirement and source/ELF receipts remain required external bindings.']}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    seal = sub.add_parser('seal')
    seal.add_argument('input', type=Path)
    seal.add_argument('output', type=Path)
    observer = sub.add_parser('observe')
    observer.add_argument('--plan', type=Path, required=True)
    observer.add_argument('--run-id', required=True)
    observer.add_argument('--owner', type=Path, required=True)
    observer.add_argument('--output', type=Path, required=True)
    report = sub.add_parser('report')
    report.add_argument('directory', type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    if args.command == 'seal':
        plan = load_json(args.input)
        plan['schedule'] = schedule(plan)
        validate_plan(plan)
        write_json(args.output, plan)
        print(digest(args.output))
    elif args.command == 'observe':
        observe(args.plan, args.run_id, args.owner, args.output)
    else:
        write_json(args.directory / 'summary.json', series_report(args.directory))


if __name__ == '__main__':
    main()
