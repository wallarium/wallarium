#!/usr/bin/python3
"""Finite, opt-in layer-shell probe in an owned nested niri. Never desktop replacement.

Default only validates arguments. --run requires the coordinator's native/GPU slot.
Logs are private local evidence, not an automatic visual/audio acceptance verdict.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import re
import signal
import socket
import struct
import stat
import subprocess
import sys
import tempfile
import shutil
import time

ROOT = Path(__file__).resolve().parents[1]
PROTECTED = (2816146, 2816147)
CONFIG = 'input {\n    keyboard {\n        xkb {}\n    }\n}\nhotkey-overlay {\n    skip-at-startup\n}\n'


# Cleanup has one aggregate wall budget; no per-child accumulation.
CLEANUP_SECONDS = 12
REGISTRY = None


def identity(pid):
    base = Path('/proc') / str(pid)
    before = (base / 'stat').read_text().rsplit(') ', 1)[1].split()
    exe = os.readlink(base / 'exe')
    after = (base / 'stat').read_text().rsplit(') ', 1)[1].split()
    if before[19] != after[19] or before[1] != after[1]:
        raise ProcessLookupError(pid)
    return {'pid': pid, 'ppid': int(after[1]), 'starttime': int(after[19]), 'exe': exe}


def stable_identity(left, right):
    return all(left[key] == right[key] for key in ('pid', 'starttime', 'exe'))


def pin_discovered(record, membership):
    """A discovery snapshot is not authority after PID reuse or reparenting."""
    if record['pid'] in PROTECTED:
        return None
    fd = os.pidfd_open(record['pid'])
    try:
        current = identity(record['pid'])
        if current != record or not membership(current):
            os.close(fd)
            return None
        return fd, record
    except BaseException:
        os.close(fd)
        raise


def descendants(roots):
    found = set(roots)
    rows = {}
    for entry in Path('/proc').iterdir():
        if entry.name.isdecimal():
            try:
                row = identity(int(entry.name))
                rows[row['pid']] = row
            except (OSError, ValueError):
                pass
    changed = True
    while changed:
        changed = False
        for pid, row in rows.items():
            if row['ppid'] in found and pid not in found:
                found.add(pid)
                changed = True
    return {pid: rows[pid] for pid in found-set(roots)}


def registry_update(children=None, tracked=None, scopes=None):
    if REGISTRY is None:
        return
    value = json.loads(REGISTRY.read_text()) if REGISTRY.exists() else {}
    if children is not None:
        value['children'] = [identity(child.pid) for child in children if child.poll() is None]
    if tracked is not None:
        value['tracked'] = [record for _, record in tracked.values()]
    if scopes is not None:
        value['scopes'] = scopes
    temporary = REGISTRY.with_suffix('.tmp')
    save(temporary, value)
    temporary.replace(REGISTRY)


def remember_descendants(children, tracked):
    roots = [child.pid for child in children if child.poll() is None]
    rows = descendants(roots)
    for pid, record in rows.items():
        if pid in tracked:
            continue
        try:
            parent_record = rows.get(record['ppid']) or identity(record['ppid'])
            pinned = pin_discovered(record, lambda current: current['ppid'] in set(roots)|set(rows)
                                    and identity(current['ppid']) == parent_record)
            if pinned:
                tracked[pid] = pinned
        except (OSError, ValueError):
            pass
    registry_update(children, tracked)


def scope_info(unit, env, timeout=3):
    command = ['systemctl', '--user', 'show', unit, '--property=InvocationID,ControlGroup,ActiveState']
    data = subprocess.check_output(command, env=env, text=True, stderr=subprocess.STDOUT, timeout=timeout)
    return dict(line.split('=', 1) for line in data.splitlines() if '=' in line)


def cgroup_pids(group):
    if not group.startswith('/user.slice/') or '..' in group.split('/'):
        raise RuntimeError('unexpected owned browser cgroup path')
    path = Path('/sys/fs/cgroup') / group.lstrip('/') / 'cgroup.procs'
    try:
        return {int(value) for value in path.read_text().split()}
    except FileNotFoundError:
        return set()


def remember_scopes(tracked, scopes, env):
    for fd, record in list(tracked.values()):
        try:
            if select.select([fd], [], [], 0)[0]:
                continue
            current = identity(record['pid'])
            if current['starttime'] != record['starttime'] or select.select([fd], [], [], 0)[0]:
                continue
            # A live pinned process may exec/reparent while retaining ownership.
            # Refresh only after starttime and both pidfd liveness fences agree.
            record.update(current)
            argv = (Path('/proc') / str(record['pid']) / 'cmdline').read_bytes().split(b'\0')
            units = {argv[index+1].decode() for index, arg in enumerate(argv[:-1])
                     if arg in (b'--unit', b'--caps-bootstrap')}
            # Bootstrap argv can disappear during exec. A pinned owned descendant's
            # current cgroup is equally exact ownership evidence, without global unit scans.
            for line in (Path('/proc') / str(record['pid']) / 'cgroup').read_text().splitlines():
                if line.startswith('0::'):
                    units.add(Path(line[3:]).name)
            for unit in units:
                if not re.fullmatch(r'wlr-web-[0-9a-f]{32}\.scope', unit) or unit in scopes:
                    continue
                info = scope_info(unit, env)
                # Scope name is supplemented by current cgroup membership.
                if info.get('InvocationID') and record['pid'] in cgroup_pids(info.get('ControlGroup', '')):
                    # Authority is committed only after all potentially blocking metadata
                    # reads: an exited/reused source PID must not adopt a foreign scope.
                    final_identity = identity(record['pid'])
                    if final_identity != current or select.select([fd], [], [], 0)[0]:
                        continue
                    scopes[unit] = info
                    registry_update(scopes=scopes)
        except (OSError, ValueError, subprocess.SubprocessError):
            continue
    for unit, info in scopes.items():
        for pid in cgroup_pids(info['ControlGroup']):
            if pid in tracked:
                continue
            try:
                record = identity(pid)
                pinned = pin_discovered(record, lambda current: current['pid'] in cgroup_pids(info['ControlGroup'])
                                        and scope_info(unit, env).get('InvocationID') == info['InvocationID'])
                if pinned:
                    tracked[pid] = pinned
            except (OSError, ValueError, subprocess.SubprocessError):
                pass
    registry_update(tracked=tracked, scopes=scopes)


def cgroup_memory_metrics(group, root=Path('/sys/fs/cgroup')):
    """Read bounded counters only from a previously verified scope ControlGroup."""
    if not group.startswith('/user.slice/') or '..' in group.split('/'):
        raise ValueError('unexpected verified scope cgroup path')
    directory = root / group.lstrip('/')
    result = {}
    for name in ('memory.current', 'memory.peak', 'memory.events'):
        try:
            with (directory / name).open('rb') as stream:
                raw = stream.read(16385)
            if len(raw) > 16384:
                raise ValueError('metric exceeds 16384 bytes')
            text = raw.decode('ascii').strip()
            def counter(value):
                if not re.fullmatch(r'[0-9]+', value) or len(value) > 20 or int(value) > (1 << 64)-1:
                    raise ValueError('expected unsigned 64-bit counter')
                return int(value)
            if name == 'memory.events':
                values = {}
                for line in text.splitlines():
                    fields = line.split()
                    if len(fields) != 2 or not re.fullmatch(r'[a-z][a-z0-9_]*', fields[0]) or fields[0] in values:
                        raise ValueError('invalid or duplicate memory.events counter')
                    values[fields[0]] = counter(fields[1])
                if not values:
                    raise ValueError('empty memory.events')
                result[name] = {'status': 'measured', 'counts': values}
            else:
                result[name] = {'status': 'measured', 'bytes': counter(text)}
        except (OSError, UnicodeError, ValueError) as error:
            result[name] = {'status': 'unmeasured', 'reason': f'{type(error).__name__}: {error}'}
    return result


def owned_tree_sample(children, tracked, scopes=None):
    records = {record['pid']: record for _, record in tracked.values()}
    for child in children:
        if child.poll() is None:
            try:
                records[child.pid] = identity(child.pid)
            except ProcessLookupError:
                pass
    samples = []
    for record in records.values():
        try:
            if stable_identity(identity(record['pid']), record):
                samples.append(sample(record['pid']))
        except (OSError, ValueError):
            pass
    scope_samples = {}
    for unit, info in (scopes or {}).items():
        members = cgroup_pids(info['ControlGroup'])
        rows = [row for row in samples if row['pid'] in members]
        scope_samples[unit] = {'cgroup_memory': cgroup_memory_metrics(info['ControlGroup']),
                              'member_pids': sorted(members), 'sampled_count': len(rows),
                              'rss_kib_sum': sum(int(row['rss_kib'].split()[0]) for row in rows if row['rss_kib']),
                              'fd_count_sum': sum(row['fd_count'] for row in rows)}
    return {'rss_semantics': 'RSS sums double-count shared pages and do not account for all memfd/page-cache memory; mapped resident pages may enter RSS; not cgroup aggregate budget',
            'scopes': scope_samples, 'process_count': len(samples), 'rss_kib_sum': sum(int(row['rss_kib'].split()[0])
            for row in samples if row['rss_kib']), 'fd_count_sum': sum(row['fd_count'] for row in samples),
            'processes': samples}


def cleanup_owned(children, tracked, scopes, env, budget=CLEANUP_SECONDS):
    """Pin first, parallel TERM, bounded exact-scope stops, parallel KILL and verify."""
    began = time.monotonic()
    deadline = began+budget
    errors, pins = [], dict(tracked)
    for child in children:
        if child.poll() is not None:
            continue
        try:
            record = identity(child.pid)
            pinned = pin_discovered(record, lambda current: current['ppid'] == os.getpid())
            if pinned:
                if child.pid in pins:
                    os.close(pinned[0])
                else:
                    pins[child.pid] = pinned
        except (OSError, ValueError) as error:
            errors.append(f'child pin failed: {child.pid}: {error}')

    def send(sig):
        for fd, record in pins.values():
            try:
                # pidfd pins identity; reparenting after discovery is legitimate.
                if not select.select([fd], [], [], 0)[0]:
                    signal.pidfd_send_signal(fd, sig)
            except ProcessLookupError:
                pass
            except OSError as error:
                errors.append(f'owned signal failed {record}: {error}')

    def wait_until(until):
        while time.monotonic() < until:
            for child in children:
                child.poll()
            if all(select.select([fd], [], [], 0)[0] for fd, _ in pins.values()):
                break
            time.sleep(min(.02, max(0, until-time.monotonic())))

    send(signal.SIGTERM)
    wait_until(min(deadline, began+2))
    # Reserve the final three seconds for all-process KILL and exit confirmation.
    for unit, saved in scopes.items():
        remaining = deadline-time.monotonic()-3
        if remaining <= 0:
            errors.append(f'aggregate scope cleanup budget exhausted: {unit}')
            continue
        try:
            current = scope_info(unit, env, timeout=min(1, remaining))
            if not current.get('InvocationID'):
                continue
            if current['InvocationID'] != saved['InvocationID']:
                errors.append(f'scope identity changed; refused stop: {unit}')
                continue
            remaining = deadline-time.monotonic()-3
            if remaining <= 0:
                raise TimeoutError('aggregate cleanup deadline')
            subprocess.run(['systemctl', '--user', '--no-block', 'stop', unit], env=env,
                           check=True, capture_output=True, timeout=min(1, remaining))
        except (OSError, subprocess.SubprocessError, TimeoutError) as error:
            errors.append(f'owned scope stop/check: {unit}: {error}')
    send(signal.SIGKILL)
    wait_until(deadline)
    leaks = [record for fd, record in pins.values() if not select.select([fd], [], [], 0)[0]]
    for unit, saved in scopes.items():
        try:
            remaining = cgroup_pids(saved['ControlGroup'])
            saved['remaining_pids'] = sorted(remaining)
            if remaining:
                errors.append(f'owned scope remains populated: {unit}: {remaining}')
            available = deadline-time.monotonic()
            if available <= 0:
                errors.append(f'scope final state unverified at aggregate deadline: {unit}')
            else:
                try:
                    current = scope_info(unit, env, timeout=min(1, available))
                    saved['after_cleanup'] = current
                    if current.get('InvocationID') and current['InvocationID'] != saved['InvocationID']:
                        errors.append(f'scope identity changed during cleanup: {unit}')
                    if current.get('ActiveState') not in ('inactive', 'failed', None):
                        errors.append(f'owned scope still active after cleanup: {unit}')
                except subprocess.CalledProcessError as error:
                    diagnostic = str(error.output or '')
                    if 'not found' not in diagnostic and 'not loaded' not in diagnostic:
                        errors.append(f'scope final state unavailable: {unit}: {error}')
                except subprocess.SubprocessError as error:
                    errors.append(f'scope final state unavailable: {unit}: {error}')
        except OSError as error:
            errors.append(str(error))
    for fd, _ in pins.values():
        os.close(fd)
    for child in children:
        child.poll()
    return {'cleanup_errors': errors, 'owned_descendant_leaks': leaks, 'owned_scopes': scopes,
            'cleanup_seconds': time.monotonic()-began, 'cleanup_budget_seconds': budget}


def fingerprint(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def stop(child, deadline=None):
    """External stop bounded by both the event deadline and shared phased cleanup."""
    if child.poll() is not None:
        return
    budget = min(3, deadline-time.monotonic()) if deadline is not None else 3
    if budget <= 0:
        raise TimeoutError('event stop deadline exceeded')
    result = cleanup_owned([child], {}, {}, dict(os.environ), budget=budget)
    if result['cleanup_errors'] or result['owned_descendant_leaks']:
        raise RuntimeError(f'owned event stop failed: {result}')


def ipc(env, *args):
    return json.loads(subprocess.check_output(
        ['niri', 'msg', '--json', *args], env=env, timeout=3, stderr=subprocess.STDOUT))



def screenshot_action(env, path, audit):
    """Only this action permits an empty successful reply; data IPC stays strict."""
    if not path.is_absolute():
        raise ValueError('private screenshot path must be absolute')
    command = ['niri', 'msg', '--json', 'action', 'screenshot-screen',
               '--show-pointer', 'false', '--path', str(path)]
    audit.update(command=command, socket=env['NIRI_SOCKET'], timeout_seconds=3)
    try:
        reply = subprocess.run(command, env=env, timeout=3, capture_output=True)
        audit.update(returncode=reply.returncode, stdout=reply.stdout.decode(errors='replace'),
                     stderr=reply.stderr.decode(errors='replace'))
        reply.check_returncode()
        audit['reply'] = json.loads(reply.stdout) if reply.stdout.strip() else None
        audit['reply_kind'] = 'json' if reply.stdout.strip() else 'empty_success'
    except subprocess.SubprocessError as error:
        audit['error'] = f'{type(error).__name__}: {error}'
        if isinstance(error, subprocess.TimeoutExpired):
            audit.update(stdout=(error.stdout or b'').decode(errors='replace'),
                         stderr=(error.stderr or b'').decode(errors='replace'))
        raise


def sockets(runtime, prefix):
    return [p for p in runtime.glob(prefix) if stat.S_ISSOCK(p.stat().st_mode)]


def sample(pid):
    base = Path('/proc') / str(pid)
    fields = (base / 'stat').read_text().rsplit(') ', 1)[1].split()
    status = dict(line.split(':', 1) for line in (base / 'status').read_text().splitlines() if ':' in line)
    return {**identity(pid), 'utime_ticks': int(fields[11]), 'stime_ticks': int(fields[12]),
            'rss_kib': status.get('VmRSS', '').strip(), 'threads': status.get('Threads', '').strip(),
            'fd_count': len(list((base / 'fd').iterdir()))}


def single_engine_environment(nested_env, host_runtime):
    """Host user-manager runtime, absolute owned nested Wayland/IPC endpoints."""
    engine_env = dict(nested_env)
    engine_env['XDG_RUNTIME_DIR'] = host_runtime
    return engine_env


def supervised(args, pipe):
    os.umask(0o077)
    directory = ROOT / 'artifacts' / 'audio-daily'
    directory.mkdir(parents=True, exist_ok=True)
    report = Path(tempfile.mkdtemp(prefix='nested-', dir=directory))
    runtime = Path(tempfile.mkdtemp(prefix='wlr-probe-', dir='/tmp'))
    runtime.chmod(0o700)
    config = runtime / 'config.kdl'
    config.write_text(CONFIG)
    (report / 'config.kdl').write_text(CONFIG)
    children = []
    tracked = {}
    scopes = {}
    protected = {str(pid): identity(pid) for pid in PROTECTED if Path(f'/proc/{pid}').exists()}
    result = {'status': 'FAIL', 'protected_before': protected, 'engine_sha256': fingerprint(args.engine) if not args.compositor_only else None,
              'duration': args.duration, 'events': [], 'runtime': str(runtime)}
    started = time.monotonic()
    print(report, flush=True)
    control_env = dict(os.environ)
    try:
        env = dict(os.environ)
        host_runtime = env['XDG_RUNTIME_DIR']
        if 'DBUS_SESSION_BUS_ADDRESS' not in env:
            env['DBUS_SESSION_BUS_ADDRESS'] = 'unix:path=' + str(Path(env['XDG_RUNTIME_DIR']) / 'bus')
        parent_socket = Path(env['WAYLAND_DISPLAY'])
        if not parent_socket.is_absolute():
            parent_socket = Path(env['XDG_RUNTIME_DIR']) / parent_socket
        if not stat.S_ISSOCK(parent_socket.stat().st_mode):
            raise RuntimeError('parent Wayland socket is not a socket')
        pulse = Path(env['XDG_RUNTIME_DIR']) / 'pulse/native'
        if 'PULSE_SERVER' not in env and pulse.exists():
            env['PULSE_SERVER'] = 'unix:' + str(pulse)
        env.update(XDG_RUNTIME_DIR=str(runtime), WAYLAND_DISPLAY=str(parent_socket),
                   XDG_CONFIG_HOME=str(runtime), XDG_CACHE_HOME=str(runtime / 'cache'),
                   XDG_DATA_HOME=str(runtime / 'data'), WINIT_UNIX_BACKEND='wayland')
        control_env = single_engine_environment(env, host_runtime)
        for key in ('NIRI_SOCKET', 'DISPLAY', 'WAYLAND_SOCKET', 'NIRI_CONFIG'):
            env.pop(key, None)
        validation = subprocess.run(['niri', 'validate', '--config', str(config)], env=env,
                                    capture_output=True, timeout=5)
        (report / 'config-validation.stdout').write_bytes(validation.stdout)
        (report / 'config-validation.stderr').write_bytes(validation.stderr)
        validation.check_returncode()
        with (report / 'niri.log').open('wb') as log:
            niri = subprocess.Popen(['niri', '--config', str(config)], env=env,
                                    stdout=log, stderr=subprocess.STDOUT)
        children.append(niri)
        registry_update(children=children)
        result['niri'] = identity(niri.pid)
        ready_deadline = time.monotonic() + 15
        while True:
            if niri.poll() is not None:
                raise RuntimeError('nested niri exited before readiness')
            if time.monotonic() > ready_deadline:
                raise RuntimeError('nested sockets/readiness deadline exceeded')
            ns = sockets(runtime, 'niri*.sock')
            ws = sockets(runtime, 'wayland-*')
            if len(ns) == len(ws) == 1:
                env.update(NIRI_SOCKET=str(ns[0]), WAYLAND_DISPLAY=str(ws[0]))
                try:
                    outputs = ipc(env, 'outputs')
                    active = [name for name, value in outputs.items() if value.get('current_mode') is not None]
                    if len(active) == 1:
                        break
                except (subprocess.SubprocessError, ValueError):
                    pass
            if select.select([pipe], [], [], .2)[0] and not os.read(pipe, 1):
                raise RuntimeError('parent lost during readiness')
        output = active[0]
        result.update(output=output, outputs_before=outputs, socket=env['NIRI_SOCKET'])
        engine = None
        if not args.compositor_only:
            command = [str(args.engine), 'background', str(args.project), '--assets', str(args.assets),
                       '--monitor', output, '--forever', '--fps', str(args.fps)]
            for argument in args.engine_arg:
                command.extend(argument.split('=', 1))
            result['command'] = command
            engine_env = single_engine_environment(env, host_runtime)
            result['engine_endpoints'] = {key: engine_env.get(key) for key in
                                          ('XDG_RUNTIME_DIR', 'WAYLAND_DISPLAY', 'NIRI_SOCKET',
                                           'DBUS_SESSION_BUS_ADDRESS', 'PULSE_SERVER',
                                           'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME')}
            with (report / 'engine.log').open('wb') as log:
                engine = subprocess.Popen(command, env=engine_env, stdout=log, stderr=subprocess.STDOUT)
            children.append(engine)
            registry_update(children=children)
            result['engine'] = identity(engine.pid)
        began = time.monotonic()
        next_sample = began
        events = list(args.event)
        with (report / 'samples.jsonl').open('w') as samples:
            while time.monotonic() - began < args.duration:
                elapsed = time.monotonic() - began
                if (engine is not None and engine.poll() is not None) or niri.poll() is not None:
                    raise RuntimeError('owned process exited before probe deadline')
                if select.select([pipe], [], [], 0)[0] and not os.read(pipe, 1):
                    raise RuntimeError('parent lost; stopping owned processes')
                if events and elapsed >= events[0][0]:
                    at, action, value = events.pop(0)
                    argv = ['output', output, action] + ([value] if value else [])
                    event = {'at': elapsed, 'requested': argv}
                    result['events'].append(event)
                    # Unsupported backend operation is a failure, never a synthetic lifecycle pass.
                    event['reply'] = ipc(env, *argv)
                    event['outputs_after'] = ipc(env, 'outputs')
                remember_descendants(children, tracked)
                remember_scopes(tracked, scopes, control_env)
                if time.monotonic() >= next_sample:
                    samples.write(json.dumps({'elapsed': elapsed, 'engine': sample(engine.pid) if engine else None,
                                              'niri': sample(niri.pid), 'layers': ipc(env, 'layers'),
                                              'outputs': ipc(env, 'outputs'),
                                              'owned_tree': owned_tree_sample(children, tracked, scopes)}) + '\n')
                    samples.flush()
                    next_sample = time.monotonic() + 5
                time.sleep(.1)
        result['status'] = 'COMPLETED_NOT_VISUALLY_VERIFIED'
    except BaseException as error:
        result['error'] = f'{type(error).__name__}: {error}'
    finally:
        result['shutdown_kind'] = 'external_SIGTERM_then_bounded_SIGKILL_not_graceful_proof'
        result['descendants'] = [record for _, record in tracked.values()]
        result.update(cleanup_owned(children, tracked, scopes, control_env))
        shutil.rmtree(runtime)
        result['protected_after'] = {str(pid): identity(pid) for pid in PROTECTED if Path(f'/proc/{pid}').exists()}
        if result['protected_after'] != protected or result['cleanup_errors'] or result['owned_descendant_leaks']:
            result['status'] = 'FAIL'
        result['wall_seconds'] = time.monotonic() - started
        # Keep private configuration/socket provenance; never unlink a shared runtime.
        save(report / 'result.json', result)
    return 0 if result['status'] == 'COMPLETED_NOT_VISUALLY_VERIFIED' else 1


def owned_socket_peer(path, expected):
    """A reused pathname is acceptable only for this exact live owned server."""
    snapshot = path.lstat()
    if not stat.S_ISSOCK(snapshot.st_mode) or snapshot.st_uid != os.getuid():
        return False
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(.1)
        connection.connect(str(path))
        peer_pid, peer_uid, _ = struct.unpack('3i', connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    after = path.lstat()
    return (peer_pid == expected['pid'] and peer_uid == os.getuid()
            and (snapshot.st_dev, snapshot.st_ino) == (after.st_dev, after.st_ino))


def own_socket_pair(runtime, pid, before, expected=None):
    expected = identity(pid) if expected is None else expected
    if expected['pid'] != pid:
        return None
    pinned = pin_discovered(expected, lambda current: current == expected)
    if pinned is None:
        return None
    fd, _ = pinned
    candidates = []
    try:
        for path in sockets(runtime, f'niri.*.{pid}.sock'):
            match = re.fullmatch(r'niri\.(wayland-[0-9]+)\.([0-9]+)\.sock', path.name)
            if not match or path in before:
                continue
            wayland = runtime / match[1]
            try:
                # Both peers must be the new owned PID, even if Wayland reused an old path.
                if not owned_socket_peer(path, expected) or not owned_socket_peer(wayland, expected):
                    continue
                if identity(pid) != expected or select.select([fd], [], [], 0)[0]:
                    continue
                candidates.append((path, wayland))
            except OSError:
                continue
        if len(candidates) > 1:
            raise RuntimeError('ambiguous owned compositor sockets')
        if identity(pid) != expected or select.select([fd], [], [], 0)[0]:
            return None
        return candidates[0] if candidates else None
    finally:
        os.close(fd)


def lease_owned(pid, runtime):
    # Observe without attempting LOCK_EX: observation never contends with the engine.
    directory = runtime / 'wallarium-audio'
    if not directory.exists():
        return False
    for fd in (Path('/proc') / str(pid) / 'fd').iterdir():
        try:
            target = Path(os.readlink(fd))
            if target.parent == directory:
                info = (fd.parent.parent / 'fdinfo' / fd.name).read_text()
                if any('ADVISORY' in line and 'WRITE' in line and f' {pid} ' in line
                       for line in info.splitlines() if line.startswith('lock:')):
                    return True
        except (FileNotFoundError, ProcessLookupError):
            pass
    return False


def pair_probe(args, pipe):
    """Two owned outputs, shared lease namespace, evidence-gated transition pilot."""
    os.umask(0o077)
    directory = ROOT / 'artifacts/audio-daily'
    directory.mkdir(parents=True, exist_ok=True)
    report = Path(tempfile.mkdtemp(prefix='pair-', dir=directory))
    runtime = Path(tempfile.mkdtemp(prefix='wlr-pair-', dir='/tmp'))
    runtime.chmod(0o700)
    env = dict(os.environ)
    original_runtime = Path(env['XDG_RUNTIME_DIR'])
    parent = Path(env['WAYLAND_DISPLAY'])
    if not parent.is_absolute():
        parent = original_runtime / parent
    env.setdefault('DBUS_SESSION_BUS_ADDRESS', 'unix:path=' + str(original_runtime / 'bus'))
    env.setdefault('PULSE_SERVER', 'unix:' + str(original_runtime / 'pulse/native'))
    env.update(XDG_RUNTIME_DIR=str(runtime), WAYLAND_DISPLAY=str(parent),
               XDG_CONFIG_HOME=str(runtime), XDG_CACHE_HOME=str(runtime / 'cache'),
               XDG_DATA_HOME=str(runtime / 'data'), WINIT_UNIX_BACKEND='wayland')
    for key in ('DISPLAY', 'NIRI_SOCKET', 'WAYLAND_SOCKET', 'NIRI_CONFIG'):
        env.pop(key, None)
    children, tracked, scopes, clients = [], {}, {}, {}
    protected = {str(pid): identity(pid) for pid in PROTECTED if Path(f'/proc/{pid}').exists()}
    result = {'status': 'FAIL', 'protected_before': protected, 'engine_sha256': fingerprint(args.engine),
              'runtime': str(runtime), 'events': [], 'group': args.pair_group,
              'proof_limit': 'lease/native PID census; backend zero-before-open fence and audio/ROI observer required separately'}
    print(report, flush=True)
    began = time.monotonic()
    deadline = began + args.duration
    census = (report / 'census.jsonl').open('w')
    next_resource = began
    previous_census = None

    def check():
        if time.monotonic() >= deadline:
            raise RuntimeError('pair finite deadline exceeded before required lifecycle fences')
        if select.select([pipe], [], [], 0)[0] and not os.read(pipe, 1):
            raise RuntimeError('parent lost')
        remember_descendants(children, tracked)
        remember_scopes(tracked, scopes, env)

    def event(name, **fields):
        now = time.monotonic()
        result['events'].append({'event': name, 'monotonic': now, 'elapsed': now-began, **fields})
        return now

    def exit_observed(label, client, kind):
        child = client[kind]
        if child.poll() is not None and kind not in client['exits_observed']:
            client['exits_observed'].add(kind)
            event('owned_exit_observed', client=label, kind=kind,
                  identity=client['identities'][kind], returncode=child.returncode)

    def external_stop(label, client, kind):
        requested = event('external_stop_requested', client=label, kind=kind,
                          identity=client['identities'][kind])
        stop(client[kind], deadline)
        exit_observed(label, client, kind)
        return requested

    def launch(label, project):
        check()
        before = set(runtime.iterdir())
        config = runtime / f'{label}-{len(children)}.kdl'
        config.write_text(CONFIG)
        (report / config.name).write_text(CONFIG)
        with (report / f'{label}-niri-{len(children)}.log').open('wb') as log:
            child = subprocess.Popen(['niri', '--config', str(config)], env=env, stdout=log, stderr=subprocess.STDOUT)
        children.append(child)
        compositor_identity = identity(child.pid)
        registry_update(children=children)
        until = min(deadline, time.monotonic() + 10)
        while time.monotonic() < until:
            check()
            if child.poll() is not None:
                raise RuntimeError('pair compositor exited before ready')
            mapping = own_socket_pair(runtime, child.pid, before, expected=compositor_identity)
            if mapping:
                ipc_socket, wayland = mapping
                local = dict(env, NIRI_SOCKET=str(ipc_socket), WAYLAND_DISPLAY=str(wayland))
                outputs = ipc(local, 'outputs')
                active = [key for key, value in outputs.items() if value.get('current_mode') is not None]
                if len(active) != 1:
                    raise RuntimeError('pair compositor must have exactly one own output')
                break
            time.sleep(.05)
        else:
            raise RuntimeError('pair owned socket readiness failed')
        command = [str(args.engine), 'background', str(project), '--assets', str(args.assets),
                   '--monitor', active[0], '--forever', '--fps', str(args.fps), '--audio-group', args.pair_group]
        for arg in args.engine_arg:
            command.extend(arg.split('=', 1))
        with (report / f'{label}-engine-{len(children)}.log').open('wb') as log:
            spawn_requested = time.monotonic()
            engine = subprocess.Popen(command, env=local, stdout=log, stderr=subprocess.STDOUT)
            spawn_completed = time.monotonic()
        children.append(engine)
        registry_update(children=children)
        client = {'niri': child, 'engine': engine, 'env': local, 'output': active[0],
                  'identities': {'niri': identity(child.pid), 'engine': identity(engine.pid)},
                  'exits_observed': set(), 'native_seen': False, 'native_release_observed': False,
                  'lease_seen': False, 'lease_release_observed': False}
        clients[label] = client
        result['events'].append({'event': 'launch', 'client': label, 'elapsed': time.monotonic()-began,
                                 'niri': identity(child.pid), 'engine': identity(engine.pid),
                                 'wayland': str(wayland), 'ipc': str(ipc_socket), 'command': command,
                                 'outputs': outputs,
                                 'engine_spawn_requested_monotonic': spawn_requested,
                                 'engine_spawn_requested_elapsed': spawn_requested-began,
                                 'engine_spawn_completed_monotonic': spawn_completed,
                                 'scene_epoch_basis': 'engine internal start; spawn bounds are observations, no epoch override'})
        return client

    def observe():
        nonlocal next_resource, previous_census
        check()
        raw = subprocess.check_output(['pactl', '-f', 'json', 'list', 'sink-inputs'], env=env, timeout=2)
        streams = json.loads(raw)
        # Own test sink is mandatory. The observer sees only streams routed to it.
        own = [stream for stream in streams if str(stream['sink']) == str(sink_index)]
        rows = {}
        for label, client in clients.items():
            engine = client['engine']
            for kind in ('niri', 'engine'):
                exit_observed(label, client, kind)
            native = [stream for stream in own if str(stream.get('properties', {}).get('application.process.id')) == str(engine.pid)]
            alive = engine.poll() is None
            lease = lease_owned(engine.pid, runtime) if alive else False
            if native:
                client['native_seen'] = True
            elif client['native_seen'] and not client['native_release_observed']:
                client['native_release_observed'] = True
                event('old_native_stream_absence_observed', client=label, identity=client['identities']['engine'],
                      basis='first own-sink census without this previously observed engine PID; not exact release instant')
            if lease:
                client['lease_seen'] = True
            elif client['lease_seen'] and not client['lease_release_observed']:
                client['lease_release_observed'] = True
                event('old_lease_absence_observed', client=label, identity=client['identities']['engine'],
                      basis='first fdinfo/process-exit observation without prior lease; not exact release instant')
            rows[label] = {'alive': alive, 'pid': engine.pid, 'lease': lease,
                           'returncode': engine.returncode, 'native_stream_ids': [stream['index'] for stream in native]}
        now = time.monotonic()
        row = {'elapsed': now-began, 'clients': rows, 'own_sink_streams': own,
               'census_gap_seconds': now-previous_census if previous_census else None}
        previous_census = now
        if now >= next_resource:
            row['owned_tree'] = owned_tree_sample(children, tracked, scopes)
            row['resources'] = {label: {kind: sample(client[kind].pid)
                                        for kind in ('engine', 'niri') if client[kind].poll() is None}
                                for label, client in clients.items()}
            next_resource = now+5
        census.write(json.dumps(row)+'\n'); census.flush()
        return rows, own

    def owner(label, maximum=5, anchor=None):
        anchor = time.monotonic() if anchor is None else anchor
        until = min(deadline, anchor+maximum)
        positive = None
        while time.monotonic() < until:
            tick = time.monotonic()
            rows, own = observe()
            state = rows.get(label, {})
            if state.get('lease') and len(state.get('native_stream_ids', [])) == 1 and len(own) == 1:
                observed = time.monotonic()
                if positive is None:
                    positive = event('first_unique_positive_observed', client=label,
                                     bound_anchor_monotonic=anchor, seconds_from_anchor=observed-anchor)
                if observed >= until:
                    break
                if observed-positive >= .5:
                    result['events'].append({'event': 'positive_owner_window', 'client': label,
                                             'elapsed': time.monotonic()-began, 'window_seconds': .5,
                                             'first_unique_positive_monotonic': positive,
                                             'bound_anchor_monotonic': anchor,
                                             'seconds_from_anchor': time.monotonic()-anchor})
                    return
            else:
                positive = None
            time.sleep(max(0, .1-(time.monotonic()-tick)))
        raise RuntimeError(f'{label}: no positive lease + unique native stream window within {maximum}s')

    def steady_owner(label, seconds):
        started = event('steady_owner_window_started', client=label, requested_seconds=seconds)
        until = started+seconds
        if until >= deadline:
            raise RuntimeError('steady owner window exceeds original pair deadline')
        while True:
            tick = time.monotonic()
            if tick >= deadline:
                raise RuntimeError('steady owner observation reached pair deadline')
            rows, own = observe()
            state = rows.get(label, {})
            if not state.get('lease') or len(state.get('native_stream_ids', [])) != 1 or len(own) != 1:
                raise RuntimeError(f'{label}: unique ownership lost during steady observation')
            observed = time.monotonic()
            if observed >= deadline:
                raise RuntimeError('steady owner observation exceeded pair deadline')
            if observed >= until:
                event('steady_owner_window_completed', client=label, requested_seconds=seconds,
                      observed_seconds=observed-started)
                return
            time.sleep(min(until-observed, max(0, .1-(observed-tick))))

    def screenshots(stage):
        if args.screenshots:
            for label, client in clients.items():
                if client['niri'].poll() is None:
                    audit = {'stage': stage, 'client': label}
                    event('private_screenshot_action_requested', audit=audit)
                    try:
                        screenshot_action(client['env'], report / f'{stage}-{label}.png', audit)
                    finally:
                        audit['reply_observed_elapsed'] = time.monotonic()-began

    try:
        sink_name = next(arg.split('=', 1)[1] for arg in args.engine_arg if arg.startswith('--audio-sink='))
        sinks = json.loads(subprocess.check_output(['pactl', '-f', 'json', 'list', 'sinks'], env=env, timeout=2))
        matches = [sink['index'] for sink in sinks if sink['name'] == sink_name]
        if len(matches) != 1:
            raise RuntimeError('exact explicit own sink not found')
        sink_index = matches[0]
        result['sink'] = {'name': sink_name, 'index': sink_index}
        a = launch('A', args.project)
        owner('A')
        b = launch('B', args.peer_project)
        owner('A')
        screenshots('both')
        loss_requested = external_stop('A', a, 'niri')
        owner('B', anchor=loss_requested)
        screenshots('B_takeover')
        if args.pair_phase_observe_seconds > 0:
            steady_owner('B', args.pair_phase_observe_seconds)
        external_stop('A', a, 'engine')
        a = launch('A', args.project)
        owner('B')
        screenshots('A_return_B_owner')
        if args.pair_engine_crash:
            fd = os.pidfd_open(b['engine'].pid)
            try:
                crash_requested = event('owning_engine_SIGKILL_requested', client='B',
                                        identity=b['identities']['engine'])
                signal.pidfd_send_signal(fd, signal.SIGKILL)
            finally:
                os.close(fd)
            owner('A', anchor=crash_requested)
            external_stop('B', b, 'niri')
            launch('B', args.peer_project)
            owner('A')
            screenshots('B_return_A_owner')
        result['status'] = 'COMPLETED_OBSERVER_FENCES_REQUIRED'
    except BaseException as error:
        result['error'] = f'{type(error).__name__}: {error}'
    finally:
        result.update(cleanup_owned(children, tracked, scopes, env))
        result['protected_after'] = {str(pid): identity(pid) for pid in PROTECTED if Path(f'/proc/{pid}').exists()}
        if result['cleanup_errors'] or result['owned_descendant_leaks'] or result['protected_after'] != protected:
            result['status'] = 'FAIL'
        result['shutdown_kind'] = 'external_signals_not_graceful_proof'
        result['wall_seconds'] = time.monotonic()-began
        census.close()
        shutil.rmtree(runtime)
        save(report / 'result.json', result)
    return 0 if result['status'] == 'COMPLETED_OBSERVER_FENCES_REQUIRED' else 1


def parse_event(value):
    fields = value.split(':', 2)
    if len(fields) < 2 or fields[1] not in ('off', 'on', 'mode', 'scale'):
        raise argparse.ArgumentTypeError('event is SECONDS:off|on or SECONDS:mode|scale:VALUE')
    try:
        at = float(fields[0])
    except ValueError as error:
        raise argparse.ArgumentTypeError('invalid event time') from error
    if not 0 < at < 600 or (fields[1] in ('mode', 'scale')) != (len(fields) == 3):
        raise argparse.ArgumentTypeError('invalid event time/value')
    return at, fields[1], fields[2] if len(fields) == 3 else None


def wait_supervisor(pid, supervisor_record, write_fd, duration, registry):
    """Bounded parent; timeout performs independently pinned emergency cleanup."""
    deadline = time.monotonic()+duration+45+CLEANUP_SECONDS
    interrupted = False
    while time.monotonic() < deadline:
        try:
            waited, status = os.waitpid(pid, os.WNOHANG)
            if waited:
                os.close(write_fd)
                return os.waitstatus_to_exitcode(status)
            time.sleep(.1)
        except KeyboardInterrupt:
            if not interrupted:
                os.close(write_fd)
                write_fd = None
                interrupted = True
                deadline = min(deadline, time.monotonic()+CLEANUP_SECONDS+2)
    if write_fd is not None:
        os.close(write_fd)
    pins, errors = {}, []
    rows = descendants([pid])
    try:
        current = identity(pid)
        if stable_identity(current, supervisor_record):
            rows[pid] = current
    except OSError:
        pass
    journal = json.loads(registry.read_text()) if registry.exists() else {}
    for saved in journal.get('children', [])+journal.get('tracked', []):
        try:
            current = identity(saved['pid'])
            if stable_identity(current, saved):
                rows[current['pid']] = current
        except OSError:
            pass
    for record in rows.values():
        try:
            pinned = pin_discovered(record, lambda current: current == record)
            if pinned:
                pins[record['pid']] = pinned
        except OSError as error:
            errors.append(str(error))
    result = cleanup_owned([], pins, journal.get('scopes', {}), dict(os.environ))
    result['reason'] = 'parent supervisor deadline; independent exact-owned emergency cleanup'
    result['discovery_errors'] = errors
    # No blocking waitpid even if the kernel cannot reap an uninterruptible process.
    until = time.monotonic()+1
    while time.monotonic()<until:
        if os.waitpid(pid, os.WNOHANG)[0]:
            break
        time.sleep(.02)
    else:
        result['supervisor_not_reaped'] = True
    save(registry.with_suffix('.watchdog.json'), result)
    return 1


def main():
    global REGISTRY
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--engine', type=Path, default=ROOT / 'target/release/wallarium')
    parser.add_argument('--project', type=Path)
    parser.add_argument('--assets', type=Path)
    parser.add_argument('--compositor-only', action='store_true', help='qualify owned compositor only, maximum five seconds')
    parser.add_argument('--duration', type=int, default=120, choices=range(1, 601), metavar='1..600')
    parser.add_argument('--peer-project', type=Path, help='two-compositor pair pilot (maximum 30 seconds)')
    parser.add_argument('--pair-group', help='unique explicit shared audio group for pair')
    parser.add_argument('--pair-phase-observe-seconds', type=float, default=0,
                        help='pair-only steady B owner observation after first takeover, 0..3 seconds')
    parser.add_argument('--pair-engine-crash', action='store_true')
    parser.add_argument('--screenshots', action='store_true', help='private nested output screenshots only')
    parser.add_argument('--fps', type=int, default=30, choices=range(1, 61), metavar='1..60')
    parser.add_argument('--engine-arg', action='append', default=[], help='one argument; use --engine-arg=--flag')
    parser.add_argument('--event', action='append', type=parse_event, default=[])
    parser.add_argument('--run', action='store_true', help='launch native/GPU only with coordinator slot')
    args = parser.parse_args()
    if not 0 <= args.pair_phase_observe_seconds <= 3:
        parser.error('--pair-phase-observe-seconds must be 0..3')
    if args.pair_phase_observe_seconds and not args.peer_project:
        parser.error('--pair-phase-observe-seconds requires --peer-project')
    if args.peer_project:
        if args.compositor_only or not args.pair_group or args.event or args.duration > 30:
            parser.error('pair requires --pair-group, --duration <=30, no --event/compositor-only')
        if not re.fullmatch(r'[A-Za-z0-9_.-]{1,64}', args.pair_group):
            parser.error('invalid pair-group')
        if not any(arg.startswith('--audio-sink=') for arg in args.engine_arg):
            parser.error('pair requires explicit --engine-arg=--audio-sink=OWNED_SINK')
        if any(arg.startswith('--audio-group=') for arg in args.engine_arg):
            parser.error('pair group is controlled by --pair-group')
    elif args.pair_group or args.pair_engine_crash:
        parser.error('--pair-group/--pair-engine-crash require --peer-project')
    if args.compositor_only:
        args.duration = min(args.duration, 5)
    elif args.project is None or args.assets is None:
        parser.error('--project and --assets required unless --compositor-only')
    # These are the only optional engine parameters; lifecycle/monitor/timers remain owned here.
    allowed = ('--audio-volume=', '--audio-source=', '--audio-sink=', '--audio-group=',
               '--web-timezone=', '--web-helper=', '--web-runtime=')
    if any(not argument.startswith(allowed) for argument in args.engine_arg):
        parser.error('engine-arg must be an allowlisted --name=value audio/web option')
    if any(event[0] >= args.duration for event in args.event):
        parser.error('events must precede the finite deadline')
    args.event.sort()
    if not args.run:
        print('DRY RUN: arguments valid; no compositor, engine, audio or GPU launched')
        return 0
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        parser.error('use /usr/bin/python3 with Linux pidfd APIs')
    for key in ('WAYLAND_DISPLAY', 'XDG_RUNTIME_DIR'):
        if not os.environ.get(key):
            parser.error(f'{key} is required')
    if not args.compositor_only:
        args.engine = args.engine.resolve(strict=True)
        args.project = args.project.resolve(strict=True)
        args.assets = args.assets.resolve(strict=True)
        if args.peer_project:
            args.peer_project = args.peer_project.resolve(strict=True)
    registry_dir = ROOT / "artifacts/audio-daily"
    registry_dir.mkdir(parents=True, exist_ok=True)
    registry_fd, registry_name = tempfile.mkstemp(prefix="supervisor-", suffix=".json", dir=registry_dir)
    os.fchmod(registry_fd, 0o600)
    os.close(registry_fd)
    REGISTRY = Path(registry_name)
    save(REGISTRY, {})
    read_fd, write_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(write_fd)
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, lambda *_: (_ for _ in ()).throw(InterruptedError('probe interrupted')))
        os._exit(pair_probe(args, read_fd) if args.peer_project else supervised(args, read_fd))
    os.close(read_fd)
    supervisor_record = identity(pid)
    return wait_supervisor(pid, supervisor_record, write_fd, args.duration, REGISTRY)



if __name__ == '__main__':
    sys.exit(main())
