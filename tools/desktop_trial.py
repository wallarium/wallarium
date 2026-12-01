#!/usr/bin/python3
"""A temporary, explicit desktop trial with private restore state and a watchdog.

Dry-run is the default. Only the exact Abstract Landscape Almamu profile is eligible.
The detached watchdog owns all process changes; a closed parent pipe triggers restore.
"""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
WORKSHOP = "1888636115"
PROFILE = "abstract-landscape"
MAX_PROC_BYTES = 1 << 20


class TrialError(Exception):
    """A precondition or supervised operation failed without widening the scope."""


def bounded_read(path):
    with open(path, "rb") as stream:
        data = stream.read(MAX_PROC_BYTES + 1)
    if len(data) > MAX_PROC_BYTES:
        raise TrialError("process metadata exceeds limit")
    return data


def file_identity(path):
    path = Path(path)
    info = path.stat()
    if not path.is_file() or not os.access(path, os.X_OK):
        raise TrialError("required executable is not a runnable regular file")
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return [info.st_dev, info.st_ino, info.st_size, digest]


def snapshot(pid):
    """Capture a same-user Linux process; recheck starttime after reading metadata."""
    base = Path("/proc") / str(pid)
    if base.stat().st_uid != os.getuid():
        raise TrialError("process belongs to another user")
    before = bounded_read(base / "stat").rsplit(b") ", 1)[1].split()
    if before[0] == b"Z":
        raise ProcessLookupError(pid)
    argv = [item.decode("utf-8") for item in bounded_read(base / "cmdline").split(b"\0") if item]
    env = {}
    for entry in bounded_read(base / "environ").split(b"\0"):
        if entry:
            key, value = entry.split(b"=", 1)
            env[key.decode("utf-8")] = value.decode("utf-8")
    record = {"pid": pid, "starttime": int(before[19]), "argv": argv,
              "exe": os.readlink(base / "exe"), "cwd": os.readlink(base / "cwd"),
              "env": env}
    after = bounded_read(base / "stat").rsplit(b") ", 1)[1].split()
    if before[19] != after[19] or after[0] == b"Z":
        raise ProcessLookupError(pid)
    if not argv or record["exe"].endswith(" (deleted)") or record["cwd"].endswith(" (deleted)"):
        raise TrialError("process has no restorable executable, arguments, or cwd")
    return record


def same_process(saved, current):
    return all(saved[key] == current[key] for key in ("pid", "starttime", "exe", "cwd", "argv"))


def same_command(saved, current):
    return all(saved[key] == current[key] for key in ("exe", "cwd", "argv", "env"))


def current_process(saved):
    try:
        current = snapshot(saved["pid"])
        return current if same_process(saved, current) else None
    except (OSError, TrialError, UnicodeError, ValueError):
        return None


def profile_args(output):
    return ["--screen-root", output, "--bg", WORKSHOP, "--scaling", "fill", "--clamp", "border",
            "--layer", "background", "--no-audio-processing", "--set-property", "tint=1"]


def profile_output(record):
    if Path(record["exe"]).name != "linux-wallpaperengine":
        return None
    argv = record["argv"]
    if len(argv) < 3 or argv[1] != "--screen-root":
        return None
    output = argv[2]
    return output if argv[1:] == profile_args(output) else None


def discover_processes():
    records = []
    for path in Path("/proc").iterdir():
        if not path.name.isdecimal():
            continue
        try:
            # Avoid reading other application environments during discovery.
            if path.stat().st_uid != os.getuid() or Path(os.readlink(path / "exe")).name != "linux-wallpaperengine":
                continue
            record = snapshot(int(path.name))
            output = profile_output(record)
            if output:
                record["output"] = output
                record["executable_identity"] = file_identity(record["exe"])
                records.append(record)
        except (OSError, TrialError, UnicodeError, ValueError):
            continue
    return records


def active_outputs():
    try:
        result = subprocess.run(["niri", "msg", "--json", "outputs"], check=True,
                                capture_output=True, text=True, timeout=5)
        data = json.loads(result.stdout)
        return sorted(name for name, value in data.items() if value.get("current_mode") is not None)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise TrialError("cannot read active niri outputs") from error


def select_originals(records, outputs):
    selected = []
    for output in outputs:
        matches = [record for record in records if record["output"] == output]
        if len(matches) != 1:
            raise TrialError(f"active output {output}: expected one exact Almamu profile, found {len(matches)}")
        selected.append(matches[0])
    if not selected:
        raise TrialError("no active output is eligible")
    not_tested = sorted({record["output"] for record in records} - set(outputs))
    return selected, not_tested


def steam_paths(project, assets):
    roots = [Path.home() / ".local/share/Steam/steamapps", Path.home() / ".steam/steam/steamapps"]
    if project is None:
        project = next((root / "workshop/content/431960" / WORKSHOP for root in roots
                        if (root / "workshop/content/431960" / WORKSHOP / "project.json").is_file()), None)
    if assets is None:
        assets = next((root / "common/wallpaper_engine/assets" for root in roots
                       if (root / "common/wallpaper_engine/assets").is_dir()), None)
    if project is None or assets is None:
        raise TrialError("provide --project and --assets for this Steam library")
    project, assets = Path(project).resolve(strict=True), Path(assets).resolve(strict=True)
    if not (project / "project.json").is_file() or not assets.is_dir():
        raise TrialError("project.json or shared assets are missing")
    return project, assets


def prepare_plan(engine, project, assets, duration):
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        raise TrialError("Linux Python pidfd APIs are required; use /usr/bin/python3 tools/desktop_trial.py")
    if not os.environ.get("WAYLAND_DISPLAY") or not os.environ.get("XDG_RUNTIME_DIR"):
        raise TrialError("an active Wayland session is required")
    engine = Path(engine).resolve(strict=True)
    identity = file_identity(engine)
    project, assets = steam_paths(project, assets)
    selected, not_tested = select_originals(discover_processes(), active_outputs())
    inspect = subprocess.run([str(engine), "inspect", str(project), "--assets", str(assets)],
                             capture_output=True, text=True, timeout=20)
    if inspect.returncode:
        raise TrialError("Rust inspect failed; no desktop processes were changed")
    commands = [[str(engine), "background", str(project), "--assets", str(assets),
                 "--monitor", record["output"], "--duration", str(duration), "--fps", "30"]
                for record in selected]
    return {"schema_version": 1, "profile": PROFILE, "duration": duration, "fps": 30,
            "scaling": "fill", "tint": True, "originals": selected,
            "not_tested_outputs": not_tested, "engine": str(engine), "engine_identity": identity,
            "commands": commands, "engine_cwd": str(ROOT), "engine_env": dict(os.environ),
            "inspect": inspect.stdout.strip(), "phase": "prepared", "restore_needed": [],
            "rust_processes": [], "restored": [], "restore_errors": []}


def save_state(path, state):
    temporary = path.with_suffix(".tmp")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    try:
        with os.fdopen(fd, "w") as stream:
            json.dump(state, stream, indent=2)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise


def state_directory():
    base = ROOT / "artifacts/desktop-trial"
    base.mkdir(parents=True, exist_ok=True, mode=0o700)
    if base.is_symlink() or base.stat().st_uid != os.getuid():
        raise TrialError("private state directory has unsafe ownership or is a symlink")
    os.chmod(base, 0o700)
    path = base / f"{time.time_ns()}-{os.getpid()}"
    path.mkdir(mode=0o700)
    return path


def stop_exact(record, timeout=3):
    """Signal a pidfd only after comparing its captured process identity."""
    fd = os.pidfd_open(record["pid"])
    try:
        current = snapshot(record["pid"])
        if not same_process(record, current):
            raise TrialError("original process identity changed; refusing to signal")
        signal.pidfd_send_signal(fd, signal.SIGTERM)
        if not select.select([fd], [], [], timeout)[0]:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            if not select.select([fd], [], [], 2)[0]:
                raise TrialError("original process did not exit after its exact pidfd was killed")
    finally:
        os.close(fd)


def stop_owned(children):
    failures = []
    for child in children:
        if child.poll() is None:
            child.terminate()
    for child in children:
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            child.kill()
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                failures.append(f"owned Rust process {child.pid} did not exit")
    return failures


def find_command(record):
    for path in Path("/proc").iterdir():
        if not path.name.isdecimal():
            continue
        try:
            if path.stat().st_uid != os.getuid() or os.readlink(path / "exe") != record["exe"]:
                continue
            candidate = snapshot(int(path.name))
            if same_command(record, candidate):
                return candidate
        except (OSError, TrialError, UnicodeError, ValueError):
            continue
    return None


def restore_originals(state, directory):
    errors, restored = [], []
    for record in state["originals"]:
        if record["pid"] not in state["restore_needed"]:
            continue
        try:
            existing = current_process(record) or find_command(record)
            if existing:
                restored.append({"output": record.get("output"), "pid": existing["pid"], "method": "already running"})
                continue
            if file_identity(record["exe"]) != record["executable_identity"]:
                raise TrialError("saved Almamu executable changed; automatic restore refused")
            for attempt in range(3):
                try:
                    log_context = (directory / f"restore-{record['pid']}.log").open("ab")
                except OSError:
                    # Restore must not depend on a writable artifacts filesystem.
                    log_context = contextlib.nullcontext(subprocess.DEVNULL)
                with log_context as log:
                    child = subprocess.Popen(record["argv"], executable=record["exe"], cwd=record["cwd"],
                                             env=record["env"], stdout=log, stderr=subprocess.STDOUT,
                                             start_new_session=True)
                try:
                    child.wait(timeout=0.75)
                except subprocess.TimeoutExpired:
                    current = snapshot(child.pid)
                    if not same_command(record, current):
                        stop_owned([child])
                        raise TrialError("restored process command differs from saved command")
                    restored.append({"output": record.get("output"), "pid": child.pid, "method": "restarted",
                                     "starttime": current["starttime"]})
                    break
            else:
                raise TrialError("saved command exited early on all three restore attempts")
        except (OSError, TrialError, ValueError) as error:
            errors.append(f"output {record.get('output', '?')}: {error}")
    state["restored"], state["restore_errors"] = restored, errors
    return errors


def watchdog(path, control_fd):
    """Sole mutator: restores originals on EOF, deadline, failure, and soft signals."""
    directory = path.parent
    state = json.loads(path.read_text())
    children, handles = [], []
    interrupted = False

    def request_stop(_signum, _frame):
        nonlocal interrupted
        interrupted = True

    signal.signal(signal.SIGTERM, request_stop)
    signal.signal(signal.SIGINT, request_stop)
    failed = False
    try:
        if file_identity(state["engine"]) != state["engine_identity"]:
            raise TrialError("Rust executable changed after preflight")
        connected = active_outputs()
        if any(record["output"] not in connected for record in state["originals"]):
            raise TrialError("a selected output disconnected after preflight; refusing to stop originals")
        # Check every original before stopping any; pidfd identity is checked again at signal time.
        for record in state["originals"]:
            if current_process(record) is None or file_identity(record["exe"]) != record["executable_identity"]:
                raise TrialError("original process changed after preflight")
        if select.select([control_fd], [], [], 0)[0] and not os.read(control_fd, 1):
            raise TrialError("parent exited before trial start")
        state["phase"] = "stopping originals"
        save_state(path, state)
        for record in state["originals"]:
            state["restore_needed"].append(record["pid"])
            save_state(path, state)
            stop_exact(record)
        deadline = time.monotonic() + state["duration"]
        for index, command in enumerate(state["commands"]):
            log = (directory / f"rust-{index}.log").open("ab")
            handles.append(log)
            child = subprocess.Popen(command, cwd=state["engine_cwd"], env=state["engine_env"],
                                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            children.append(child)
            state["rust_processes"].append({"pid": child.pid, "argv": command})
            save_state(path, state)
        state["phase"] = "running"
        save_state(path, state)
        while time.monotonic() < deadline and not interrupted:
            if select.select([control_fd], [], [], min(0.1, max(0, deadline - time.monotonic())))[0]:
                if not os.read(control_fd, 1):
                    state["end_reason"] = "parent pipe closed"
                    break
            codes = [child.poll() for child in children]
            if any(code is not None and code != 0 for code in codes):
                raise TrialError(f"Rust background failed: {codes}")
            if all(code == 0 for code in codes):
                state["end_reason"] = "Rust duration completed"
                break
        state.setdefault("end_reason", "signal" if interrupted else "watchdog duration deadline")
    except BaseException as error:
        failed = True
        state["failure"] = str(error)
    finally:
        state["phase"] = "restoring"
        try:
            save_state(path, state)
        except OSError:
            pass
        try:
            state["cleanup_errors"] = stop_owned(children)
        except BaseException as error:
            # Even an unexpected child-cleanup failure must not skip restoring originals.
            state["cleanup_errors"] = [str(error)]
        for log in handles:
            try:
                log.close()
            except OSError as error:
                state["cleanup_errors"].append(str(error))
        errors = restore_originals(state, directory)
        failed = failed or bool(errors) or bool(state["cleanup_errors"])
        state["phase"] = "restore failed" if errors else ("failed; restored" if failed else "restored")
        save_state(path, state)
        os.close(control_fd)
    return 1 if failed else 0


def run_trial(path):
    lock_path = path.parent.parent / "trial.lock"
    lock_fd = os.open(lock_path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    read_fd, write_fd = os.pipe()
    child = None
    try:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise TrialError("another desktop trial is active") from error
        with (path.parent / "watchdog.log").open("ab") as log:
            child = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "--watchdog", str(path),
                                      "--control-fd", str(read_fd)], pass_fds=(read_fd, lock_fd),
                                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        os.close(read_fd)
        read_fd = None
        try:
            return child.wait()
        except KeyboardInterrupt:
            os.close(write_fd)
            write_fd = None
            print("Cancellation requested; watchdog is restoring the saved wallpaper processes.")
            return child.wait(timeout=20)
    finally:
        if write_fd is not None:
            os.close(write_fd)
        if read_fd is not None:
            os.close(read_fd)
        if child is not None and child.poll() is None:
            # Do not terminate the restore owner. EOF independently requests its finally cleanup.
            try:
                child.wait(timeout=20)
            except (subprocess.TimeoutExpired, KeyboardInterrupt):
                print(f"Watchdog still owns restoration; inspect private state: {path}", file=sys.stderr)
        os.close(lock_fd)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=[PROFILE], default=PROFILE)
    parser.add_argument("--engine", type=Path,
                        default=Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "debug/wallarium")
    parser.add_argument("--project", type=Path)
    parser.add_argument("--assets", type=Path)
    parser.add_argument("--duration", type=float, default=20)
    parser.add_argument("--run", action="store_true", help="actually replace only the exact active-output profile temporarily")
    parser.add_argument("--watchdog", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--control-fd", type=int, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.watchdog is not None:
        return watchdog(args.watchdog, args.control_fd)
    if not 15 <= args.duration <= 30:
        parser.error("--duration must be between 15 and 30 seconds")
    try:
        plan = prepare_plan(args.engine, args.project, args.assets, args.duration)
        directory = state_directory()
        path = directory / "state.json"
        plan["phase"] = "prepared" if args.run else "dry-run"
        save_state(path, plan)
        outputs = ", ".join(record["output"] for record in plan["originals"])
        print(f"{'RUN' if args.run else 'DRY-RUN'}: {PROFILE}, outputs={outputs}, {args.duration:g}s, 30fps, fill, tint=true")
        if plan["not_tested_outputs"]:
            print("NOT_TESTED, untouched: " + ", ".join(plan["not_tested_outputs"]))
        print(f"Private restore state: {path}")
        if not args.run:
            print("Preflight passed. No wallpaper processes were signaled or background processes started.")
            return 0
        result = run_trial(path)
        final = json.loads(path.read_text())
        print(f"Trial: {final['phase']}; process restoration only, visual correctness requires separate acceptance.")
        return result
    except (OSError, TrialError, ValueError, subprocess.SubprocessError) as error:
        print(f"Desktop trial refused/failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
