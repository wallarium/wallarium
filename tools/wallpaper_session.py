#!/usr/bin/python3
"""Start, restart, or restore the current wallpaper session, without autostart."""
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

BASE = trial.ROOT / "artifacts/wallpaper-session"


def private_base():
    BASE.mkdir(parents=True, exist_ok=True, mode=0o700)
    if BASE.is_symlink() or BASE.stat().st_uid != os.getuid():
        raise trial.TrialError("unsafe private session directory")
    os.chmod(BASE, 0o700)


def stop_managed(saved):
    """Stop only this saved Rust lifetime, allowing a later rebuild to unlink its executable."""
    try:
        fd = os.pidfd_open(saved["pid"])
    except ProcessLookupError:
        return
    try:
        base = Path("/proc") / str(saved["pid"])
        try:
            stat = trial.bounded_read(base / "stat").rsplit(b") ", 1)[1].split()
            argv = [part.decode() for part in trial.bounded_read(base / "cmdline").split(b"\0") if part]
            exe, cwd = os.readlink(base / "exe"), os.readlink(base / "cwd")
        except FileNotFoundError:
            return
        if stat[0] == b"Z" or int(stat[19]) != saved["starttime"]:
            return
        if base.stat().st_uid != os.getuid() or argv != saved["argv"] or cwd != saved["cwd"] or exe not in (saved["exe"], saved["exe"] + " (deleted)"):
            raise trial.TrialError("saved Rust process identity changed; refusing to signal")
        signal.pidfd_send_signal(fd, signal.SIGTERM)
        if not select.select([fd], [], [], 3)[0]:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            if not select.select([fd], [], [], 2)[0]:
                raise trial.TrialError("saved Rust process did not stop")
    finally:
        os.close(fd)


def start(engine):
    latest = BASE / "latest.json"
    if latest.exists():
        old = json.loads(Path(json.loads(latest.read_text())["state"]).read_text())
        if old.get("phase") == "running":
            raise trial.TrialError("a saved session is already running; restore it before starting another")
    engine = engine.resolve(strict=True)
    engine_identity = trial.file_identity(engine)
    project, assets = trial.steam_paths(None, None)
    originals, inactive = trial.select_originals(trial.discover_processes(), trial.active_outputs())
    directory = BASE / f"{time.time_ns()}-{os.getpid()}"
    directory.mkdir(mode=0o700)
    path = directory / "state.json"
    state = {"schema_version": 1, "phase": "prepared", "originals": originals,
             "restore_needed": [], "restored": [], "restore_errors": [],
             "rust_processes": [], "engine": str(engine), "engine_identity": engine_identity,
             "untouched_outputs": inactive, "fps": 30, "scaling": "fill", "tint": True}
    trial.save_state(path, state)
    trial.save_state(latest, {"state": str(path)})
    children, logs = [], []
    committed = False
    try:
        # Prepare all log descriptors and exact commands before replacing any old process.
        commands = []
        for index, original in enumerate(originals):
            logs.append((directory / f"rust-{index}.log").open("ab"))
            commands.append([str(engine), "background", str(project), "--assets", str(assets),
                             "--monitor", original["output"], "--forever", "--fps", "30"])
        for original in originals:
            if trial.current_process(original) is None or trial.file_identity(original["exe"]) != original["executable_identity"]:
                raise trial.TrialError("Almamu identity changed before switch")
        for original, command, log in zip(originals, commands, logs):
            child = subprocess.Popen(command, cwd=trial.ROOT, stdin=subprocess.DEVNULL,
                                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            children.append(child)
            record = trial.snapshot(child.pid)
            record["output"] = original["output"]
            state["rust_processes"].append(record)
            trial.save_state(path, state)
        # An operational startup grace catches immediate exits before old surfaces are removed.
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            if any(child.poll() is not None for child in children):
                raise trial.TrialError("Rust exited during startup; original wallpaper is retained")
            time.sleep(0.05)
        for original in originals:
            state["restore_needed"].append(original["pid"])
            trial.save_state(path, state)
            trial.stop_exact(original)
        if any(child.poll() is not None for child in children):
            raise trial.TrialError("Rust exited during switch; restoring Almamu")
        state["phase"] = "running"
        trial.save_state(path, state)
        committed = True
        for record in state["rust_processes"]:
            print(f"Rust background: {record['output']}, PID {record['pid']}, continuous, 30 FPS")
        print(f"Private backup: {path}")
        print(f"Restore: /usr/bin/python3 {Path(__file__).resolve()} restore")
    except BaseException as error:
        state["failure"] = str(error)
        raise
    finally:
        if not committed:
            try:
                state["cleanup_errors"] = trial.stop_owned(children)
            finally:
                errors = trial.restore_originals(state, directory)
                state["phase"] = "restore failed" if errors else "rolled back"
                trial.save_state(path, state)
        for log in logs:
            log.close()


def load_saved_state(path):
    if path is None:
        path = Path(json.loads((BASE / "latest.json").read_text())["state"])
    path = path.resolve(strict=True)
    if not path.is_relative_to(BASE.resolve()) or path.stat().st_uid != os.getuid():
        raise trial.TrialError("restore state must belong to this user's private session directory")
    return path, json.loads(path.read_text())


def restart(path, engine):
    """Replace saved Rust sessions, including exited outputs, without resnapshotting Almamu."""
    path, state = load_saved_state(path)
    engine = engine.resolve(strict=True)
    identity = trial.file_identity(engine)
    old = state["rust_processes"]
    by_output = {}
    for record in old:
        by_output.setdefault(record["output"], record)
    if not by_output:
        raise trial.TrialError("saved state has no Rust output commands to restart")
    children, logs, replacements = [], [], []
    keep_replacements = False
    stamp = time.time_ns()
    try:
        state["phase"] = "restarting Rust"
        trial.save_state(path, state)
        for index, (output, record) in enumerate(by_output.items()):
            log = (path.parent / f"restart-{stamp}-{index}.log").open("ab")
            logs.append(log)
            command = [str(engine), *record["argv"][1:]]
            child = subprocess.Popen(command, executable=str(engine), cwd=record["cwd"],
                                     env=record["env"], stdin=subprocess.DEVNULL,
                                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            children.append(child)
            fresh = trial.snapshot(child.pid)
            fresh["output"] = output
            replacements.append(fresh)
            # Until old lifetimes stop, manual restore must know every owned process.
            state["rust_processes"] = old + replacements
            trial.save_state(path, state)
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            if any(child.poll() is not None for child in children):
                raise trial.TrialError("replacement Rust exited during startup; surviving old sessions retained")
            time.sleep(0.05)
        keep_replacements = True
        errors = []
        for record in old:
            try:
                stop_managed(record)
            except (OSError, trial.TrialError) as error:
                errors.append(str(error))
        if errors:
            state["phase"] = "replacement running; previous stop failed"
            state["restart_errors"] = errors
            trial.save_state(path, state)
            raise trial.TrialError("; ".join(errors))
        state["rust_processes"] = replacements
        state["engine"], state["engine_identity"] = str(engine), identity
        state["phase"] = "running"
        trial.save_state(path, state)
        for record in replacements:
            print(f"Rust background: {record['output']}, PID {record['pid']}, continuous, 30 FPS")
        print(f"Original Almamu backup retained: {path}")
    finally:
        if not keep_replacements:
            trial.stop_owned(children)
            state["rust_processes"] = old
            state["phase"] = "running"
            trial.save_state(path, state)
        for log in logs:
            log.close()


def restore(path):
    path, state = load_saved_state(path)
    errors = trial.restore_originals(state, path.parent)
    if errors:
        state["phase"] = "restore failed; Rust retained"
        trial.save_state(path, state)
        raise trial.TrialError("; ".join(errors))
    # Start the saved originals first, then remove only the recorded Rust lifetimes.
    stop_errors = []
    for record in state["rust_processes"]:
        try:
            stop_managed(record)
        except (OSError, trial.TrialError) as error:
            stop_errors.append(str(error))
    state["phase"] = "restored" if not stop_errors else "Almamu restored; Rust stop failed"
    state["cleanup_errors"] = stop_errors
    trial.save_state(path, state)
    print(state["phase"])
    for record in state["restored"]:
        print(f"Almamu: {record['output']}, PID {record['pid']}")
    if stop_errors:
        raise trial.TrialError("; ".join(stop_errors))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["start", "restart", "restore"])
    parser.add_argument("--engine", type=Path, default=trial.ROOT / "target/release/wallarium")
    parser.add_argument("--state", type=Path)
    args = parser.parse_args()
    try:
        if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
            raise trial.TrialError("use /usr/bin/python3 with Linux pidfd support")
        private_base()
        fd = os.open(BASE / "session.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            if args.command == "start":
                start(args.engine)
            elif args.command == "restart":
                restart(args.state, args.engine)
            else:
                restore(args.state)
        finally:
            os.close(fd)
    except (OSError, ValueError, trial.TrialError, subprocess.SubprocessError) as error:
        print(f"Wallpaper session: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
