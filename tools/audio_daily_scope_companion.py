#!/usr/bin/python3
"""Read existing exact-owned Web tree/scopes; cleanup known scopes only after engine exit.

No engine/compositor/CEF launch, no stop before natural engine exit. Explicit --run.
"""
import argparse
import json
import os
from pathlib import Path
import select
import time

import audio_daily_probe as safe


class BorrowedEngine:
    def __init__(self, record, fd):
        self.pid, self.record, self.fd = record['pid'], record, fd

    def poll(self):
        return 0 if select.select([self.fd], [], [], 0)[0] else None


def refresh_owned(borrowed, tracked, scopes, env):
    """Stage discoveries; never adopt new authority after the original root exits."""
    temporary = dict(tracked)
    staged_scopes = {unit: dict(info) for unit, info in scopes.items()}
    original_records = {pid: dict(record) for pid, (_, record) in tracked.items()}
    try:
        if borrowed.poll() is not None or safe.identity(borrowed.pid) != borrowed.record:
            return False
        # Isolate mutable identity refresh from existing committed records too.
        temporary = {pid: (fd, dict(record)) for pid, (fd, record) in tracked.items()}
        safe.remember_descendants([borrowed], temporary)
        if borrowed.poll() is not None or safe.identity(borrowed.pid) != borrowed.record:
            return False
        safe.remember_scopes(temporary, staged_scopes, env)
        # Final fences follow all discovery and scope metadata reads.
        if (safe.identity(borrowed.pid) != borrowed.record or borrowed.poll() is not None):
            return False
        tracked.update(temporary)
        scopes.update(staged_scopes)
        return True
    finally:
        # Only newly created pins are rolled back; existing proven authority survives.
        for pid, (fd, _) in temporary.items():
            if pid not in original_records and pid not in tracked:
                os.close(fd)


def run(args):
    safe.REGISTRY = None  # Companion never modifies the active driver's ownership journal.
    expected = {}
    pins = []
    for name in ('engine', 'niri', 'supervisor'):
        record = safe.identity(getattr(args, name+'_pid'))
        if record['starttime'] != getattr(args, name+'_start'):
            raise RuntimeError(f'{name} identity mismatch; no process control')
        expected[name] = record
    journal = json.loads(args.registry.read_text())
    engine = expected['engine']
    if any(expected[name]['ppid'] != expected['supervisor']['pid'] for name in ('engine', 'niri')):
        raise RuntimeError('engine/niri do not belong to exact expected supervisor')
    if not any(safe.stable_identity(engine, saved) for saved in journal.get('children', [])):
        raise RuntimeError('exact engine not present in explicit ownership journal')
    try:
        for name, record in expected.items():
            pinned = safe.pin_discovered(record, lambda current: current == record)
            if pinned is None:
                raise RuntimeError(f'{name} post-pin identity mismatch')
            pins.append(pinned)
    except BaseException:
        for fd, _ in pins:
            os.close(fd)
        raise
    borrowed = BorrowedEngine(engine, pins[0][0])
    root = safe.ROOT/'artifacts/audio-daily'
    report = root/('scope-companion-'+str(engine['pid'])+'-'+str(time.monotonic_ns()))
    report.mkdir(mode=0o700)
    os.umask(0o077)
    env = dict(os.environ)  # Host runtime must remain available to systemctl scope bus.
    result = {'status': 'OBSERVING', 'identities': expected, 'registry': str(args.registry),
              'control_runtime': env['XDG_RUNTIME_DIR'], 'scopes': {}, 'no_engine_launch': True}
    print(report, flush=True)
    tracked, scopes = {}, {}
    deadline = time.monotonic()+660
    try:
        with (report/'samples.jsonl').open('w') as samples:
            while borrowed.poll() is None:
                if time.monotonic() >= deadline:
                    raise RuntimeError('companion observation limit; engine left untouched')
                if not refresh_owned(borrowed, tracked, scopes, env):
                    continue
                samples.write(json.dumps({'monotonic': time.monotonic(),
                                          'owned_tree': safe.owned_tree_sample([borrowed], tracked, scopes)})+'\n')
                samples.flush()
                select.select([borrowed.fd], [], [], 5)
        result['engine_exit_observed_monotonic'] = time.monotonic()
        # No signal before this original engine pidfd reports exit.
        members = set()
        for info in scopes.values():
            members.update(safe.cgroup_pids(info['ControlGroup']))
        scope_pins = {pid: value for pid, value in tracked.items() if pid in members}
        result.update(safe.cleanup_owned([], scope_pins, scopes, env))
        for pid in scope_pins:
            tracked.pop(pid)
        result['status'] = 'COMPLETED_OBSERVATIONAL_AUDIT'
        if result['cleanup_errors'] or result['owned_descendant_leaks']:
            result['status'] = 'FAIL'
    except BaseException as error:
        result.update(status='FAIL', error=f'{type(error).__name__}: {error}')
    finally:
        result['scopes'] = scopes
        for fd, _ in tracked.values():
            os.close(fd)  # Observation failure never widens into stopping the active run.
        for fd, _ in pins:
            os.close(fd)
        safe.save(report/'result.json', result)
    return 0 if result['status']=='COMPLETED_OBSERVATIONAL_AUDIT' else 1


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ('engine','niri','supervisor'):
        parser.add_argument('--'+name+'-pid',type=int,required=True)
        parser.add_argument('--'+name+'-start',type=int,required=True)
    parser.add_argument('--registry',type=Path,required=True)
    parser.add_argument('--run',action='store_true')
    args=parser.parse_args()
    if not args.run:
        print('DRY RUN: no process control or native launch')
        return 0
    for key in ('XDG_RUNTIME_DIR','DBUS_SESSION_BUS_ADDRESS'):
        if not os.environ.get(key):
            parser.error('explicit host '+key+' required')
    return run(args)


if __name__=='__main__':
    raise SystemExit(main())
