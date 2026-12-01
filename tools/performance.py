#!/usr/bin/python3
"""Bounded one-output ABBAAB benchmark; shares exact pidfd restoration with desktop_trial.

Default is a read-only preflight. --run --pilot performs only short visual/telemetry
checks; --run performs the fixed six-run protocol. Private raw state is ignored by Git.
"""
import argparse
import fcntl
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time

import desktop_trial as trial

ROOT = trial.ROOT


def system_sample():
    cpu = Path('/proc/stat').read_text().splitlines()[0].split()[1:9]
    thermal = {}
    for path in Path('/sys/class/thermal').glob('thermal_zone*/temp'):
        try:
            thermal[path.parent.name] = int(path.read_text())
        except OSError:
            pass
    return {'cpu_ticks': list(map(int, cpu)), 'loadavg': Path('/proc/loadavg').read_text().strip(),
            'thermal_millicelsius': thermal,
            'ac_online': Path('/sys/class/power_supply/AC0/online').read_text().strip(),
            'platform_profile': Path('/sys/firmware/acpi/platform_profile').read_text().strip()}


def drm_clients(records):
    clients = {}
    for record in records:
        values = dict(line.split(':', 1) for line in record.splitlines() if ':' in line)
        if 'drm-client-id' not in values:
            continue
        key = values.get('drm-pdev', '').strip() + ':' + values['drm-client-id'].strip()
        clients[key] = {key: value.strip() for key, value in values.items() if key.startswith('drm-')}
    return clients


def session_locked():
    for path in Path('/proc').iterdir():
        if not path.name.isdecimal():
            continue
        try:
            if path.stat().st_uid == os.getuid() and (path / 'comm').read_text().strip() in ('hyprlock', 'swaylock', 'gtklock'):
                return True
        except OSError:
            pass
    return False


def target_pids(output):
    matches = []
    for path in Path('/proc').iterdir():
        if not path.name.isdecimal():
            continue
        try:
            name = Path(os.readlink(path / 'exe')).name
            if path.stat().st_uid != os.getuid() or name not in ('wallarium', 'linux-wallpaperengine'):
                continue
            argv = trial.bounded_read(path / 'cmdline').decode().split('\0')
            flag = '--monitor' if name == 'wallarium' else '--screen-root'
            if any(argv[i:i + 2] == [flag, output] for i in range(len(argv) - 1)):
                matches.append(int(path.name))
        except OSError:
            pass
    return sorted(matches)


def expose_workspace(state):
    workspaces = niri('workspaces')
    saved = {'active': {w['output']: w['idx'] for w in workspaces if w['is_active']},
             'focused_output': next(w['output'] for w in workspaces if w['is_focused'])}
    empty = [w for w in workspaces if w['output'] == state['output'] and w['active_window_id'] is None]
    if not empty:
        raise trial.TrialError('no empty target workspace for exposed wallpaper measurement')
    state['workspace_pending'] = saved
    trial.save_state(Path(state['state_path']), state)
    action('focus-monitor', state['output'])
    action('focus-workspace', empty[0]['idx'])
    action('focus-monitor', saved['focused_output'])
    time.sleep(0.7)
    state['visibility'] = visibility()


def visibility():
    return {'workspaces': sorted([w['id'], w['output'], w['is_active'], w['is_focused']]
                           for w in niri('workspaces')),
            'windows': sorted([w['id'], w['workspace_id'], w['layout']['tile_size'],
                                w['layout']['window_size']] for w in niri('windows'))}


MAX_TASK_SAMPLES = 256


def task_cpu_sample(base):
    """Bounded observational /proc task endpoints; TID reuse is never joined by TID alone."""
    began = time.monotonic()
    tasks = []
    vanished = 0
    errors = 0
    overflow = False
    for index, path in enumerate((base / 'task').iterdir()):
        if index >= MAX_TASK_SAMPLES:
            overflow = True
            break
        try:
            raw = trial.bounded_read(path / 'stat')
            prefix, fields = raw.rsplit(b') ', 1)
            fields = fields.split()
            tid, comm = prefix.split(b' (', 1)
            if int(tid) != int(path.name):
                raise ValueError('task identity disagrees with directory')
            tasks.append({'tid': int(tid), 'starttime': int(fields[19]),
                          'comm': comm.decode('utf-8', errors='replace'),
                          'cpu_ticks': int(fields[11]) + int(fields[12]),
                          'state': fields[0].decode('ascii')})
        except FileNotFoundError:
            vanished += 1
        except (OSError, ValueError, IndexError):
            errors += 1
    return {'status': 'UNKNOWN' if vanished or errors or overflow else 'BOUNDED_ENDPOINT_SNAPSHOT',
            'read_begin': began, 'read_end': time.monotonic(), 'tasks': tasks,
            'vanished_during_read': vanished, 'read_errors': errors, 'overflow': overflow,
            'coverage': 'observed tasks only; short-lived tasks between samples excluded; bind PID/starttime plus TID/starttime for deltas'}


def task_cpu_summary(samples):
    """CPU for matching task lifetimes at the resource endpoints, never full coverage."""
    if len(samples) < 2 or any('processes' not in sample for sample in (samples[0], samples[-1])):
        return {'status': 'UNKNOWN', 'reason': 'missing process endpoints'}

    def endpoint(sample):
        tasks = {}
        loss = False
        for process in sample['processes'].values():
            observed = process.get('task_cpu', {})
            loss |= observed.get('status') != 'BOUNDED_ENDPOINT_SNAPSHOT'
            identity = process['identity']
            for task in observed.get('tasks', []):
                key = (identity['pid'], identity['starttime'], task['tid'], task['starttime'])
                tasks[key] = task
        return tasks, loss

    first, first_loss = endpoint(samples[0])
    last, last_loss = endpoint(samples[-1])
    elapsed = samples[-1]['monotonic'] - samples[0]['monotonic']
    if elapsed <= 0:
        return {'status': 'UNKNOWN', 'reason': 'nonpositive resource span'}
    rows = []
    invalid = first_loss or last_loss
    ticks_per_second = os.sysconf('SC_CLK_TCK')
    for key in sorted(first.keys() & last.keys()):
        left, right = first[key], last[key]
        delta = right['cpu_ticks'] - left['cpu_ticks']
        if delta < 0 or left.get('role') != right.get('role'):
            invalid = True
            continue
        rows.append({'pid': key[0], 'process_starttime': key[1], 'tid': key[2], 'task_starttime': key[3],
                     'comm': right['comm'], 'role': right.get('role', 'unclassified'),
                     'cpu_ticks': delta, 'cpu_percent': delta / ticks_per_second / elapsed * 100})
    roles = {}
    for row in rows:
        roles[row['role']] = roles.get(row['role'], 0) + row['cpu_percent']
    return {'status': 'UNKNOWN' if invalid else 'MATCHED_ENDPOINT_TASKS_ONLY',
            'elapsed_seconds': elapsed, 'matched_tasks': rows, 'role_cpu_percent': roles,
            'first_only_task_lifetimes': [list(key) for key in sorted(first.keys() - last.keys())],
            'last_only_task_lifetimes': [list(key) for key in sorted(last.keys() - first.keys())],
            'coverage': 'resource endpoints only; unmatched and unseen short-lived tasks excluded; process CPU remains authoritative total'}


def proc_sample(pid, *, include_threads=False):
    base = Path('/proc') / str(pid)
    stat = trial.bounded_read(base / 'stat').rsplit(b') ', 1)[1].split()
    if stat[0] == b'Z':
        raise trial.TrialError('measured process became zombie')
    memory = {}
    for line in (base / 'smaps_rollup').read_text().splitlines():
        key, _, value = line.partition(':')
        if key in ('Rss', 'Pss'):
            memory[key.lower() + '_kib'] = int(value.split()[0])
    records = []
    for path in (base / 'fdinfo').iterdir():
        try:
            records.append(path.read_text())
        except FileNotFoundError:
            continue
    clients = drm_clients(records)
    children = []
    for path in (base / 'task').glob('*/children'):
        try:
            children.extend(int(item) for item in path.read_text().split())
        except FileNotFoundError:
            pass
    result = {'monotonic': time.monotonic(), 'cpu_ticks': int(stat[11]) + int(stat[12]),
              'starttime': int(stat[19]), **memory, 'drm': clients, 'children': sorted(set(children))}
    if include_threads:
        result['task_cpu'] = task_cpu_sample(base)
    return result


def niri(kind):
    return json.loads(subprocess.check_output(['niri', 'msg', '-j', kind], text=True, timeout=5))


def action(*args):
    subprocess.run(['niri', 'msg', 'action', *map(str, args)], check=True, capture_output=True, timeout=5)


def restore_workspace(saved):
    for output, index in saved['active'].items():
        action('focus-monitor', output)
        action('focus-workspace', index)
    action('focus-monitor', saved['focused_output'])


def screenshot(state, path):
    if not state.get('screenshots', True):
        return
    subprocess.run(['grim', '-o', state['output'], str(path)], check=True, timeout=5)


def guard(state):
    if state.get('fixture'):
        return
    if session_locked():
        raise trial.TrialError('session locked; visual run invalid')
    if niri('outputs') != state['outputs']:
        raise trial.TrialError('output configuration changed during measurement')
    if visibility() != state['visibility']:
        state['visibility_mismatch'] = visibility()
        raise trial.TrialError('workspace/window visibility changed during measurement')
    if any(trial.current_process(record) is None for record in state['unchanged']):
        raise trial.TrialError('unmeasured wallpaper process changed')


def worker(path, control_fd):
    state = json.loads(path.read_text())
    directory = path.parent
    children = []
    interrupted = False
    deadline = time.monotonic() + state['deadline_seconds']

    def stop(_signum, _frame):
        nonlocal interrupted
        interrupted = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    def wait_until(until, child=None):
        while True:
            if interrupted:
                raise trial.TrialError('signal requested restore')
            if time.monotonic() >= deadline:
                raise trial.TrialError('benchmark watchdog deadline')
            if select.select([control_fd], [], [], 0)[0] and not os.read(control_fd, 1):
                raise trial.TrialError('parent pipe closed')
            if child is not None and child.poll() is not None:
                raise trial.TrialError(f'engine exited early: {child.returncode}')
            remaining = until - time.monotonic()
            if remaining <= 0:
                return
            select.select([control_fd], [], [], min(0.1, remaining))

    failed = False
    try:
        guard(state)
        for record in state['originals']:
            if trial.current_process(record) is None or trial.file_identity(record['exe']) != record['executable_identity']:
                raise trial.TrialError('original identity changed')
        for name, identity in state['binaries'].items():
            if trial.file_identity(name) != identity:
                raise trial.TrialError('benchmark binary changed')
        wait_until(time.monotonic())
        for record in state['originals']:
            state['restore_needed'].append(record['pid'])
            trial.save_state(path, state)
            trial.stop_exact(record)
        if not state.get('fixture'):
            expose_workspace(state)
        for index, engine in enumerate(state['sequence']):
            guard(state)
            if not state.get('fixture') and target_pids(state['output']):
                raise trial.TrialError('another target wallpaper renderer is running')
            command = state['commands'][engine]
            log_path = directory / f'{index + 1}-{engine}.log'
            with log_path.open('ab') as log:
                launch = time.monotonic()
                child = subprocess.Popen(command, executable=state['executables'][engine],
                                         cwd=state['cwds'][engine], env=state['envs'][engine],
                                         stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            children.append(child)
            run = {'index': index + 1, 'engine': engine, 'pid': child.pid, 'launch_monotonic': launch}
            state['runs'].append(run)
            state['phase'] = f'run {index + 1}/{len(state["sequence"])} {engine}: startup'
            trial.save_state(path, state)
            wait_until(launch + state['startup'], child)
            if not state.get('fixture') and target_pids(state['output']) != [child.pid]:
                raise trial.TrialError('target renderer is ambiguous after launch')
            run['identity'] = trial.snapshot(child.pid)
            run['startup_sample'] = proc_sample(child.pid)
            state['phase'] = f'run {index + 1}/{len(state["sequence"])} {engine}: warmup'
            trial.save_state(path, state)
            wait_until(time.monotonic() + state['warmup'], child)
            guard(state)
            started = time.monotonic()
            state['phase'] = f'run {index + 1}/{len(state["sequence"])} {engine}: measurement'
            trial.save_state(path, state)
            samples_path = directory / f'{index + 1}-{engine}.jsonl'
            with samples_path.open('w') as samples:
                for step in range(state['sample_intervals'] + 1):
                    wait_until(started + step * state['measure'] / state['sample_intervals'], child)
                    sample = proc_sample(child.pid)
                    if not state.get('fixture'):
                        sample['system'] = system_sample()
                    if sample['starttime'] != run['identity']['starttime']:
                        raise trial.TrialError('measured process identity changed')
                    samples.write(json.dumps(sample) + '\n')
                    samples.flush()
                    guard(state)
            run['samples'] = samples_path.name
            screenshot(state, directory / f'{index + 1}-{engine}.png')
            if engine == 'A' and not state.get('fixture'):
                # Preserve existing actual-present report by allowing the engine's bounded duration exit.
                while child.poll() is None:
                    wait_until(time.monotonic() + 0.1)
                if child.returncode:
                    raise trial.TrialError('Rust failed after measurement')
            else:
                errors = trial.stop_owned([child])
                if errors:
                    raise trial.TrialError(str(errors))
            run['returncode'] = child.returncode
            trial.save_state(path, state)
            print(f'completed {index + 1}/{len(state["sequence"])} {engine}', flush=True)
        state['phase'] = 'completed; restoring'
    except BaseException as error:
        failed = True
        state['failure'] = str(error)
    finally:
        try:
            state['cleanup_errors'] = trial.stop_owned(children)
        except BaseException as error:
            state['cleanup_errors'] = [f'owned-child cleanup: {error}']
        try:
            errors = trial.restore_originals(state, directory)
        except BaseException as error:
            errors = [f'original restore: {error}']
            state['restore_errors'] = errors
        if not state.get('fixture') and not errors:
            try:
                state['restored_exact'] = all(trial.find_command(record) is not None for record in state['originals'])
                state['unchanged_exact'] = all(trial.current_process(record) is not None for record in state['unchanged'])
                if not state['restored_exact'] or not state['unchanged_exact']:
                    raise trial.TrialError('post-restore exact process verification failed')
                if not session_locked():
                    time.sleep(1)
                    screenshot(state, directory / 'restored.png')
                else:
                    state['restore_visual_unavailable'] = 'session locked'
            except BaseException as error:
                state['cleanup_errors'].append(f'post-restore verification: {error}')
        if state.get('workspace_pending'):
            try:
                restore_workspace(state['workspace_pending'])
                state.pop('workspace_pending')
            except BaseException as error:
                state['cleanup_errors'].append(f'workspace restore: {error}')
        failed |= bool(errors) or bool(state['cleanup_errors'])
        state['phase'] = 'failed; restored' if failed else 'completed; restored'
        if errors:
            state['phase'] = 'restore failed'
        trial.save_state(path, state)
        os.close(control_fd)
    return int(failed)


def prepare(pilot):
    if session_locked():
        raise trial.TrialError('unlock the session before visual benchmarking')
    # Reuse exact process discovery, executable fingerprints, inspect and restore records.
    plan = trial.prepare_plan(ROOT / 'target/release/wallarium', None, None, 20)
    originals = [record for record in plan['originals'] if record['output'] == 'HDMI-A-1']
    if len(originals) != 1:
        raise trial.TrialError('requires exactly one HDMI-A-1 original')
    original = originals[0]
    warmup, measure, startup = (2, 4, 3) if pilot else (30, 120, 3)
    duration = startup + warmup + measure + 3
    rust = plan['commands'][plan['originals'].index(original)].copy()
    rust[rust.index('--duration') + 1] = str(duration)
    almamu = original['argv'] + ['--fps', '30']
    outputs = niri('outputs')
    mode = outputs['HDMI-A-1']['modes'][outputs['HDMI-A-1']['current_mode']]
    if outputs['HDMI-A-1']['logical']['scale'] != 1.0:
        raise trial.TrialError('protocol requires HDMI-A-1 scale 1.0')
    if (mode['width'], mode['height']) != (2560, 1440):
        raise trial.TrialError('protocol requires HDMI-A-1 2560x1440')
    return {'schema': 1, 'pilot': pilot, 'output': 'HDMI-A-1', 'outputs': outputs,
            'visibility': visibility(), 'originals': originals, 'unchanged': [r for r in plan['originals'] if r not in originals],
            'restore_needed': [], 'restored': [], 'restore_errors': [], 'runs': [],
            'binaries': {plan['engine']: plan['engine_identity'], original['exe']: original['executable_identity'],
                         str(Path(original['exe']).parent / 'liblinux-wallpaperengine-lib.so'):
                         trial.file_identity(Path(original['exe']).parent / 'liblinux-wallpaperengine-lib.so')},
            'commands': {'A': rust, 'B': almamu},
            'executables': {'A': plan['engine'], 'B': original['exe']},
            'cwds': {'A': str(ROOT), 'B': original['cwd']},
            'envs': {'A': dict(os.environ), 'B': original['env']},
            'sequence': 'AB' if pilot else 'ABBAAB', 'startup': startup, 'warmup': warmup,
            'measure': measure, 'sample_intervals': measure, 'deadline_seconds': 60 if pilot else 1050,
            'phase': 'prepared', 'clk_tck': os.sysconf('SC_CLK_TCK')}


def launch(path):
    lock_path = ROOT / 'artifacts/desktop-trial/trial.lock'
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    lock_fd = os.open(lock_path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    read_fd, write_fd = os.pipe()
    child = None
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with (path.parent / 'watchdog.log').open('ab') as log:
            child = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), '--worker', str(path),
                                      '--control-fd', str(read_fd)], pass_fds=(read_fd, lock_fd),
                                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        os.close(read_fd)
        read_fd = None
        try:
            return child.wait()
        except KeyboardInterrupt:
            os.close(write_fd)
            write_fd = None
            return child.wait(timeout=20)
    finally:
        if write_fd is not None:
            os.close(write_fd)
        if read_fd is not None:
            os.close(read_fd)
        if child is not None and child.poll() is None:
            try:
                child.wait(timeout=20)
            except subprocess.TimeoutExpired:
                print(f'Watchdog retains restore ownership: {path}', file=sys.stderr)
        os.close(lock_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--run', action='store_true')
    parser.add_argument('--pilot', action='store_true')
    parser.add_argument('--trace-wayland', action='store_true', help='pilot only: record actual buffer dimensions')
    parser.add_argument('--worker', type=Path, help=argparse.SUPPRESS)
    parser.add_argument('--control-fd', type=int, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.worker:
        return worker(args.worker, args.control_fd)
    if args.trace_wayland and not args.pilot:
        parser.error('--trace-wayland is limited to the pilot')
    os.umask(0o077)
    state = prepare(args.pilot)
    if args.trace_wayland:
        state['envs']['B'] = {**state['envs']['B'], 'WAYLAND_DEBUG': 'client'}
    base = ROOT / 'artifacts/performance'
    base.mkdir(parents=True, exist_ok=True, mode=0o700)
    directory = base / f'{time.time_ns()}-{os.getpid()}'
    directory.mkdir(mode=0o700)
    path = directory / 'state.json'
    state['state_path'] = str(path)
    trial.save_state(path, state)
    print(f'Private plan/state: {path}', flush=True)
    return launch(path) if args.run else 0


if __name__ == '__main__':
    raise SystemExit(main())
