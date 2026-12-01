#!/usr/bin/env python3
"""Cooperative Linux heavy-command lock, complete log and atomic evidence receipt."""
import argparse
import ctypes
import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
INPUTS = ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'README.md',
          '.editorconfig', '.gitignore', '.github',
          'upstream.lock.json', 'crates', 'tools', 'docs', 'fixtures')


def sources():
    """Hash regular UTF-8 source inputs; exclude binary assets and symlinks."""
    result = {}
    for name in INPUTS:
        base = ROOT / name
        for path in ([base] if base.is_file() else base.rglob('*') if base.exists() else []):
            if path.is_symlink() or not path.is_file() or '__pycache__' in path.parts:
                continue
            data = path.read_bytes()
            try:
                data.decode('utf-8')
            except UnicodeDecodeError:
                continue
            if b'\0' not in data:
                result[str(path.relative_to(ROOT))] = {'sha256': hashlib.sha256(data).hexdigest(),
                                                      'mode': path.stat().st_mode & 0o777}
    return result


def atomic_json(path, value):
    temporary = path.with_suffix('.tmp')
    with temporary.open('x') as stream:
        json.dump(value, stream, indent=2)
        stream.write('\n')
        stream.flush()
        os.fsync(stream.fileno())
    # Make all fallible durability work precede publication. The final rename
    # is atomic, but its directory entry is not guaranteed across power loss.
    fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(temporary, path)


def children():
    # Subreaper adoption catches double-fork/setsid escape after parent exit.
    return [int(p) for p in Path(f'/proc/self/task/{os.getpid()}/children').read_text().split()]


def cleanup(grace):
    """Reap owned children; signal pinned direct children, never numeric PIDs."""
    deadline = time.monotonic() + grace
    kill_deadline = deadline + 2
    while True:
        for pid in children():
            try:
                fd = os.pidfd_open(pid)
                try:
                    # A direct child cannot be reused before we reap it. Recheck ownership.
                    if pid in children():
                        signal.pidfd_send_signal(fd, signal.SIGKILL if time.monotonic() >= deadline else signal.SIGTERM)
                finally:
                    os.close(fd)
            except ProcessLookupError:
                pass
        while True:
            try:
                pid, _ = os.waitpid(-1, os.WNOHANG)
                if pid == 0:
                    break
            except ChildProcessError:
                return True
        if time.monotonic() >= kill_deadline:
            return False
        time.sleep(.02)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kind', choices=('cpu', 'native', 'perf'))
    parser.add_argument('--jobs', type=int, default=4)
    parser.add_argument('--grace', type=float, default=2)
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    if not command or not 1 <= args.jobs <= 16 or not 0 <= args.grace <= 30:
        parser.error('command, jobs in [1, 16] and grace in [0, 30] required')
    if sys.platform != 'linux' or not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        parser.error('Linux Python with pidfd support required (try /usr/bin/python3)')
    os.umask(0o077)
    directory = ROOT / 'artifacts/environment'
    directory.mkdir(parents=True, exist_ok=True)
    run = directory / (datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%S-') + uuid.uuid4().hex)
    run.mkdir(mode=0o700)
    receipt = {'schema': 1, 'status': 'waiting', 'argv': command, 'cwd': os.getcwd(),
               'kind': args.kind, 'cargo_build_jobs': args.jobs,
               'wrapper': {'pid': os.getpid(), 'uid': os.getuid(), 'python': sys.version,
                           'executable': sys.executable,
                           'starttime_ticks': Path('/proc/self/stat').read_text().rsplit(')', 1)[1].split()[19],
                           'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip()},
               'limitations': 'Cooperative lock only. SIGKILL of wrapper prevents final receipt and cannot guarantee descendant cleanup; running/waiting is never PASS. No sandbox against hostile process reparenting.'}
    path = run / 'receipt.json'
    atomic_json(path, receipt)
    print(path, flush=True)
    caught = []
    def interrupted(number, _frame):
        caught.append(number)
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, interrupted)
    with (directory / 'heavy.lock').open('a') as lock:
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if caught:
                    receipt.update(status='interrupted_wait', signal=caught[0])
                    atomic_json(path, receipt)
                    return 128 + caught[0]
                time.sleep(.05)
        if caught:
            receipt.update(status='interrupted_before_spawn', signal=caught[0])
            atomic_json(path, receipt)
            return 128 + caught[0]
        start = time.monotonic()
        receipt.update(status='running', start=datetime.datetime.now(datetime.timezone.utc).isoformat(), source_manifest=sources())
        atomic_json(path, receipt)
        process = None
        error = None
        clean = False
        try:
            libc = ctypes.CDLL(None, use_errno=True)
            libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
            libc.prctl.restype = ctypes.c_int
            if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
                raise OSError(ctypes.get_errno(), 'PR_SET_CHILD_SUBREAPER')
            with (run / 'command.log').open('wb', buffering=0) as log:
                if caught:
                    raise InterruptedError('cancelled before spawn')
                process = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT,
                                           env={**os.environ, 'CARGO_BUILD_JOBS': str(args.jobs)}, start_new_session=True)
                receipt['child_pid'] = process.pid
                atomic_json(path, receipt)
                while process.poll() is None and not caught:
                    time.sleep(.02)
                # Preserve command result before reaping any descendants.
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=args.grace)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=2)
        except (OSError, subprocess.TimeoutExpired) as exc:
            if not isinstance(exc, InterruptedError) or not caught:
                error = f'{type(exc).__name__}: {exc}'
        finally:
            try:
                clean = cleanup(args.grace)
            except OSError as exc:
                error = f'cleanup {type(exc).__name__}: {exc}'
                clean = False
        end_sources = sources()
        changed = sorted(k for k in receipt['source_manifest'].keys() | end_sources.keys()
                         if receipt['source_manifest'].get(k) != end_sources.get(k))
        code = process.returncode if process is not None else None
        status = ('cleanup_uncertain' if not clean else 'spawn_or_supervision_error' if error else
                  'interrupted' if caught else 'source_mismatch' if changed else
                  'command_signal' if code is not None and code < 0 else 'pass' if code == 0 else 'command_failed')
        receipt.update(status=status, end=datetime.datetime.now(datetime.timezone.utc).isoformat(),
                       duration_seconds=time.monotonic()-start, exit_code=code if code is not None and code >= 0 else None,
                       signal=caught[0] if caught else -code if code is not None and code < 0 else None,
                       cleanup_complete=clean, error=error, changed_sources=changed)
        log_path = run / 'command.log'
        if log_path.exists():
            with log_path.open('rb') as stream:
                os.fsync(stream.fileno())
                receipt['log_sha256'] = hashlib.file_digest(stream, 'sha256').hexdigest()
            receipt['log_bytes'] = log_path.stat().st_size
        atomic_json(path, receipt)
        return 0 if status == 'pass' else 1


if __name__ == '__main__':
    sys.exit(main())
