"""Signal-safe ownership of the harness's subprocesses and transient scopes."""

from contextlib import contextmanager
import os
import signal
import subprocess

import live
from measure import stop


class Interrupted(KeyboardInterrupt):
    def __init__(self, signum):
        self.signum = signum
        super().__init__(f"interrupted by {signal.Signals(signum).name}")


class CleanupError(RuntimeError):
    pass


def interrupted(signum, _frame):
    raise Interrupted(signum)


@contextmanager
def defer_interrupts():
    """Finish recording an acquired handle or releasing it before raising."""
    signals = (signal.SIGINT, signal.SIGTERM)
    pending = []

    def remember(signum, _frame):
        pending.append(signum)

    previous = {sig: signal.signal(sig, remember) for sig in signals}
    try:
        yield
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
        if pending:
            signal.raise_signal(pending[0])


def userctl(*args):
    return subprocess.run(["systemctl", "--user", *args], stdin=subprocess.DEVNULL,
                          capture_output=True, text=True, timeout=10,
                          env=dict(os.environ, LC_ALL="C"))


def stop_unit(unit):
    result = userctl("stop", unit)
    if result.returncode and "not loaded" not in result.stderr and "not found" not in result.stderr:
        raise CleanupError(f"cannot stop {unit}: {result.stderr.strip()}")
    return result.returncode == 0


class Scopes:
    def __init__(self, prefix, track_browsers=False):
        self.prefix = prefix
        self.track_browsers = track_browsers
        self.launchers = {}
        self.browsers = set()

    def __enter__(self):
        return self

    def launch(self, suffix, argv, env, trace, runtime_max):
        unit = f"{self.prefix}-{suffix}.scope"
        # systemd 257+ reaches the user manager through $XDG_RUNTIME_DIR/systemd/private,
        # so systemd-run itself keeps the host runtime dir; the scoped process gets the
        # isolated one through env(1) (a scope execs the command in systemd-run's env).
        host = dict(env, XDG_RUNTIME_DIR=os.environ["XDG_RUNTIME_DIR"])
        inner = ["/usr/bin/env", f"XDG_RUNTIME_DIR={env['XDG_RUNTIME_DIR']}", *argv] \
            if env.get("XDG_RUNTIME_DIR") != os.environ["XDG_RUNTIME_DIR"] else list(argv)
        launch = ["systemd-run", "--user", "--scope", "--quiet", "--unit", unit,
                  f"--property=RuntimeMaxSec={runtime_max}s", "--property=TimeoutStopSec=8s", *inner]
        with trace.open("wb") as log, defer_interrupts():
            self.launchers[unit] = subprocess.Popen(launch, env=host, stdin=subprocess.DEVNULL,
                                                   stdout=log, stderr=log)
        return unit

    def alive(self):
        for unit, process in self.launchers.items():
            if process.poll() is not None:
                raise RuntimeError(f"{unit} exited early (status {process.returncode})")

    def record_browsers(self, groups):
        members = {pid for group in groups for pid in live.cgroup_members(group)}
        current = live.browser_scopes(live.tree(members), groups)
        self.browsers.update(path.name for path in current)
        return current

    def __exit__(self, *_):
        with defer_interrupts():
            errors = []
            if self.track_browsers:
                groups = []
                for unit in self.launchers:
                    try:
                        groups.append(live.scope_group(unit))
                    except (OSError, RuntimeError, subprocess.SubprocessError):
                        # If the parent exited, only previously observed child units
                        # still have verifiable ownership.
                        continue
                try:
                    self.record_browsers(groups)
                except OSError as error:
                    errors.append(str(error))
            for unit, process in self.launchers.items():
                stopped = False
                try:
                    stopped = stop_unit(unit)
                except (CleanupError, OSError, subprocess.SubprocessError) as error:
                    errors.append(str(error))
                try:
                    stop(process)
                    if not stopped:
                        # The launcher's StartTransientUnit can race cancellation.
                        stop_unit(unit)
                except (CleanupError, OSError, subprocess.SubprocessError) as error:
                    errors.append(str(error))
            for unit in sorted(self.browsers):
                try:
                    stop_unit(unit)
                except (CleanupError, OSError, subprocess.SubprocessError) as error:
                    errors.append(str(error))
            if errors:
                raise CleanupError("scope cleanup: " + ", ".join(errors))
