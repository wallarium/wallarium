#!/usr/bin/python3
"""Explicit finite extra eDP-1 background surface; default is CPU-only dry-run.

Never stops existing wallpaper processes or changes desktop/audio configuration.
Only the coordinating parent may --run after the approved release endurance proof.
"""
import argparse
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time
import threading

import audio_daily_probe as safe

NATIVE_SECONDS = 15
OUTER_SECONDS = 45
OPTIONS = ('--audio-volume=', '--audio-source=', '--audio-sink=', '--audio-group=',
           '--web-timezone=', '--web-helper=', '--web-runtime=')


def protected_snapshot():
    # Both existing wallpapers must still be identifiable; never signal either.
    return {str(pid): safe.identity(pid) for pid in safe.PROTECTED}


def exact_output(env):
    outputs = safe.ipc(env, 'outputs')
    output = outputs.get('eDP-1')
    if not isinstance(output, dict) or output.get('current_mode') is None or not output.get('logical'):
        raise RuntimeError('exact current eDP-1 output must be active')
    return output


def supervisor(args, read_fd, report, registry, protected, geometry):
    safe.REGISTRY = registry
    children, tracked, scopes = [], {}, {}
    result = {'status': 'FAIL', 'protected_before': protected, 'output_before': geometry,
              'engine_sha256': safe.fingerprint(args.engine),
              'safety_helper_sha256': safe.fingerprint(Path(safe.__file__)), 'native_seconds': NATIVE_SECONDS,
              'outer_seconds': OUTER_SECONDS, 'shutdown_kind': 'external_signal_not_graceful_proof'}
    timer_cancel, timer_thread, timer_fd = None, None, None
    timer_started = False
    env = dict(os.environ)  # Existing Wayland/Pulse/DBus endpoints, no private desktop namespace.
    try:
        if protected_snapshot() != protected or exact_output(env) != geometry:
            raise RuntimeError('protected wallpapers or exact output changed before launch')
        command = [str(args.engine), 'background', str(args.project), '--assets', str(args.assets),
                   '--monitor', 'eDP-1', '--forever', '--fps', '30']
        for arg in args.engine_arg:
            command.extend(arg.split('=', 1))
        result['command'] = command
        with (report / 'engine.log').open('wb') as log:
            spawned = time.monotonic()
            child = subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT)
        if child.pid in safe.PROTECTED:
            raise RuntimeError('owned child PID collided with protected wallpaper; refused supervision/signals')
        children.append(child)
        safe.registry_update(children=children)
        result['owned_engine'] = safe.identity(child.pid)
        result['spawn_requested_monotonic'] = spawned
        deadline = spawned+NATIVE_SECONDS
        timer_cancel = threading.Event()
        timer_pin = safe.pin_discovered(result['owned_engine'], lambda current: current['ppid'] == os.getpid())
        if timer_pin is None:
            raise RuntimeError('finite timer owned identity fence failed')
        timer_fd = timer_pin[0]
        def finite_engine_timer():
            try:
                if not timer_cancel.wait(max(0, deadline-time.monotonic())):
                    result['finite_stop_requested_monotonic'] = time.monotonic()
                    signal.pidfd_send_signal(timer_fd, signal.SIGTERM)
                    if not timer_cancel.wait(.5) and not select.select([timer_fd], [], [], 0)[0]:
                        signal.pidfd_send_signal(timer_fd, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError as error:
                result['finite_timer_error'] = str(error)
            finally:
                os.close(timer_fd)
        timer_thread = threading.Thread(target=finite_engine_timer, daemon=True)
        timer_thread.start()
        timer_started = True
        next_sample = spawned
        with (report / 'samples.jsonl').open('w') as samples:
            while time.monotonic() < deadline:
                if child.poll() is not None:
                    result['engine_exit_observed_monotonic'] = time.monotonic()
                    raise RuntimeError(f'owned engine exited early: {child.returncode}')
                if select.select([read_fd], [], [], 0)[0] and not os.read(read_fd, 1):
                    raise RuntimeError('parent EOF; stopping only owned resources')
                safe.remember_descendants(children, tracked)
                safe.remember_scopes(tracked, scopes, env)
                if time.monotonic() >= next_sample:
                    samples.write(json.dumps({'elapsed': time.monotonic()-spawned,
                                              'owned_tree': safe.owned_tree_sample(children, tracked, scopes)})+'\n')
                    samples.flush()
                    next_sample = time.monotonic()+5
                time.sleep(.05)
        result['status'] = 'COMPLETED_NOT_VISUALLY_VERIFIED'
    except BaseException as error:
        result['error'] = f'{type(error).__name__}: {error}'
    finally:
        result.update(safe.cleanup_owned(children, tracked, scopes, env))
        if timer_cancel is not None:
            timer_cancel.set()
            if timer_started:
                timer_thread.join(timeout=.5)
            elif timer_fd is not None:
                os.close(timer_fd)
            if timer_started and timer_thread.is_alive():
                result['cleanup_errors'].append('finite stop timer thread did not exit')
        if children and children[0].poll() is not None:
            result['engine_exit_observed_after_cleanup_monotonic'] = time.monotonic()
            result['engine_returncode'] = children[0].returncode
        try:
            result['protected_after'] = protected_snapshot()
            result['output_after'] = exact_output(env)
            if result['protected_after'] != protected or result['output_after'] != geometry:
                result['status'] = 'FAIL'
        except BaseException as error:
            result['postcheck_error'] = str(error)
            result['status'] = 'FAIL'
        if result['cleanup_errors'] or result['owned_descendant_leaks'] or result.get('finite_timer_error'):
            result['status'] = 'FAIL'
        result['completed_monotonic'] = time.monotonic()
        safe.save(report / 'result.json', result)
    return 0 if result['status'] == 'COMPLETED_NOT_VISUALLY_VERIFIED' else 1


def bounded_parent(pid, record, write_fd, registry, report, started, outer=OUTER_SECONDS):
    """Reserve 12s cleanup + 1s nonblocking reap within one outer 45s budget."""
    absolute = started+outer
    emergency_at = absolute-safe.CLEANUP_SECONDS-1
    while time.monotonic() < emergency_at:
        try:
            waited, status = os.waitpid(pid, os.WNOHANG)
            if waited:
                os.close(write_fd)
                return os.waitstatus_to_exitcode(status)
            time.sleep(.05)
        except KeyboardInterrupt:
            break
    os.close(write_fd)
    rows = safe.descendants([pid])
    try:
        current = safe.identity(pid)
        if safe.stable_identity(current, record):
            rows[pid] = current
    except OSError:
        pass
    journal = json.loads(registry.read_text()) if registry.exists() else {}
    for saved in journal.get('children', [])+journal.get('tracked', []):
        try:
            current = safe.identity(saved['pid'])
            if safe.stable_identity(current, saved):
                rows[current['pid']] = current
        except OSError:
            pass
    pins = {}
    for saved in rows.values():
        try:
            pinned = safe.pin_discovered(saved, lambda current: current == saved)
            if pinned:
                pins[saved['pid']] = pinned
        except OSError:
            pass
    remaining = max(.01, min(safe.CLEANUP_SECONDS, absolute-time.monotonic()-1))
    result = safe.cleanup_owned([], pins, journal.get('scopes', {}), dict(os.environ), budget=remaining)
    result.update(reason='external watchdog or parent interruption', outer_seconds=outer,
                  elapsed=time.monotonic()-started)
    while time.monotonic() < absolute:
        try:
            if os.waitpid(pid, os.WNOHANG)[0]:
                break
        except ChildProcessError:
            break
        time.sleep(.02)
    else:
        result['supervisor_not_reaped'] = True
    safe.save(report / 'watchdog.json', result)
    return 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--engine', type=Path, required=True)
    parser.add_argument('--project', type=Path, required=True)
    parser.add_argument('--assets', type=Path, required=True)
    parser.add_argument('--monitor', choices=['eDP-1'], required=True)
    parser.add_argument('--engine-arg', action='append', default=[])
    parser.add_argument('--run', action='store_true')
    args = parser.parse_args()
    if any(not arg.startswith(OPTIONS) for arg in args.engine_arg):
        parser.error('only allowlisted audio/web --name=value options permitted')
    if not args.run:
        print('DRY RUN: fixed15s new eDP-1 surface, outer45s watchdog; no native/GPU/audio launched')
        return 0
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        parser.error('/usr/bin/python3 Linux pidfd support required')
    for key in ('WAYLAND_DISPLAY', 'XDG_RUNTIME_DIR', 'NIRI_SOCKET'):
        if not os.environ.get(key):
            parser.error(f'explicit current {key} required')
    args.engine = args.engine.resolve(strict=True)
    args.project = args.project.resolve(strict=True)
    args.assets = args.assets.resolve(strict=True)
    if not os.access(args.engine, os.X_OK) or not (args.project / 'project.json').is_file() or not args.assets.is_dir():
        parser.error('trusted executable/project.json/assets required')
    protected = protected_snapshot()
    geometry = exact_output(dict(os.environ))
    os.umask(0o077)
    root = safe.ROOT / 'artifacts/audio-daily'
    root.mkdir(parents=True, exist_ok=True)
    report = Path(tempfile.mkdtemp(prefix='desktop-edp-', dir=root))
    registry = report / 'owned-registry.json'
    safe.save(registry, {})
    safe.REGISTRY = registry
    safe.save(report / 'plan.json', {'protected': protected, 'output': geometry,
                                  'monitor': args.monitor, 'native_seconds': NATIVE_SECONDS,
                                  'outer_seconds': OUTER_SECONDS, 'engine_sha256': safe.fingerprint(args.engine)})
    print(report, flush=True)
    read_fd, write_fd = os.pipe()
    started = time.monotonic()
    pid = os.fork()
    if pid == 0:
        os.close(write_fd)
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, lambda *_: (_ for _ in ()).throw(InterruptedError('probe interrupted')))
        os._exit(supervisor(args, read_fd, report, registry, protected, geometry))
    os.close(read_fd)
    return bounded_parent(pid, safe.identity(pid), write_fd, registry, report, started)


if __name__ == '__main__':
    sys.exit(main())
