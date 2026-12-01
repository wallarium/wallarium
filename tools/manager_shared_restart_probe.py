#!/usr/bin/python3
"""Isolated Shared restart probe (decisions `groups/shared-process-failure-group-error`, `groups/unified-restart-backoff-policy`, `groups/first-frame-failure-blocks-recovery`, `groups/user-stop-cancels-recovery`, `groups/recover-shared-whole-group`, `groups/start-apply-allowed-on-last-error`, `groups/status-restart-field-v1`): a real delegated user unit.

Runs this build's manager as a transient `systemd --user` service with
Delegate=yes/DelegateSubgroup=manager, a private HOME and a private
XDG_RUNTIME_DIR, on a headless KWin (`--virtual`, two outputs) that also lives
in that private runtime directory. The installed service, its Store, its
runtime link and the user's compositor are never touched.

The group root is crashed with SIGKILL by its exact PID, read from this probe's
own manager and checked to sit in this probe's unit cgroup. Checks:
  1. a crash is not a manager-wide error and the group comes back by itself;
  2. repeated crashes back off 1, 2, 4, 8 s and stop after five in a row with a
     visible fault (project, count, `recover`);
  3. `manager recover` starts the group again with a fresh counter;
  4. `manager stop` during the backoff cancels the pending restart.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
OUTPUTS = ["Virtual-0", "Virtual-1"]


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def run(*args, check=True, env=None):
    return subprocess.run(args, check=check, capture_output=True, text=True, env=env)


def wait(predicate, timeout, what):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    raise SystemExit(f"FAIL: timed out waiting for {what}")


class Probe:
    def __init__(self, engine, state, env, unit):
        self.engine, self.state, self.env, self.unit = engine, state, env, unit

    def cli(self, *args, check=False):
        return run(str(self.engine), "manager", *args, "--state-dir", str(self.state),
                   check=check, env=self.env)

    def status(self):
        result = self.cli("status")
        return json.loads(result.stdout) if result.returncode == 0 else None

    def group(self, status):
        """Typed v1 group and, while it runs, its diagnostics record (pid)."""
        if not status:
            return None, None
        typed = (status.get("groups") or [None])[0]
        diagnostics = (status.get("diagnostics") or {}).get("groups") or []
        running = next((group for group in diagnostics if typed
                        and typed.get("generation") is not None
                        and group.get("generation") == typed["generation"]), None)
        return typed, running

    def active(self):
        status = self.status()
        typed, running = self.group(status)
        if typed and running and all(m["stage"] == "active" for m in typed["members"]):
            return status
        return None

    def kill_root(self):
        status = self.status()
        _, running = self.group(status)
        require(running is not None, "no running group to crash")
        pid = int(running["pid"])
        cgroup = Path(f"/proc/{pid}/cgroup").read_text()
        # Only this probe's own worker: it lives inside this probe's unit.
        require(self.unit in cgroup, f"pid {pid} is not in {self.unit}: {cgroup!r}")
        os.kill(pid, signal.SIGKILL)
        return pid, time.monotonic()

    def restarted(self, old_pid):
        status = self.active()
        if status:
            _, running = self.group(status)
            if int(running["pid"]) != old_pid:
                return status
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", default=str(Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "debug"))
    parser.add_argument("--project", default=str(ROOT / "fixtures/scenes/layered-anchors"))
    parser.add_argument("--active-timeout", type=float, default=120)
    parser.add_argument("--keep", action="store_true", help="keep the temporary tree")
    options = parser.parse_args()
    bins = Path(options.bin_dir).resolve()
    engine = bins / "wallarium"
    for name in ("wallarium", "wlr-shader-worker", "wlr-script-worker"):
        require((bins / name).is_file(), f"missing {bins / name}")
    tag = f"wlr-restart-probe-{os.getpid()}"
    unit = f"{tag}.service"
    temp = Path(tempfile.mkdtemp(prefix=f"{tag}-"))
    home = temp / "home"
    runtime = temp / "runtime"
    runtime.mkdir(mode=0o700)
    (home / ".config").mkdir(parents=True, mode=0o700)
    state = temp / "state"
    assignment = {"project": options.project, "fps": 30,
                  "shader_worker": str(bins / "wlr-shader-worker"),
                  "script_worker": str(bins / "wlr-script-worker"),
                  "audio": {"volume": 0}}
    desired = {"version": 2,
               "assignments": [dict(assignment, output=output) for output in OUTPUTS],
               "groups": [{"id": "desk", "members": OUTPUTS}]}
    config = temp / "desired.json"
    config.write_text(json.dumps(desired))
    socket = "kwin-probe"
    xdg = {name: str(temp / "xdg" / name.lower()) for name in (
        "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME")}
    for path in xdg.values():
        Path(path).mkdir(parents=True, mode=0o700)
    base = {key: value for key, value in os.environ.items()
            if key not in ("WAYLAND_DISPLAY", "DISPLAY", "NIRI_SOCKET", "MANAGERPID",
                           "WLR_CONTROL_SOCKET")} | xdg | {"XDG_RUNTIME_DIR": str(runtime)}
    kwin = subprocess.Popen(
        ["kwin_wayland", "--virtual", "--output-count", "2", "--width", "640",
         "--height", "360", "--socket", socket, "--no-lockscreen", "--no-global-shortcuts"],
        env=base, stdout=subprocess.DEVNULL, stderr=(temp / "kwin.log").open("w"))
    client_env = base | {"HOME": str(home)}
    probe = Probe(engine, state, client_env, unit)
    report = {"unit": unit, "steps": []}

    def step(name, **facts):
        entry = {"step": name} | facts
        report["steps"].append(entry)
        print(json.dumps(entry), flush=True)

    try:
        wait(lambda: (runtime / socket).exists(), 20, "headless KWin socket")
        run("systemd-run", "--user", f"--unit={unit}", "--quiet",
            "-p", "Type=exec", "-p", "Delegate=yes", "-p", "DelegateSubgroup=manager",
            "-p", "KillMode=control-group", "-p", "Restart=no", "-p", "UMask=0077",
            "-p", "TimeoutStopSec=15",
            f"--setenv=HOME={home}", f"--setenv=XDG_RUNTIME_DIR={runtime}",
            f"--setenv=WAYLAND_DISPLAY={socket}", "--setenv=NIRI_SOCKET=",
            str(engine), "manager", "serve", "--state-dir", str(state))
        wait(probe.status, 30, "manager status")
        apply = probe.cli("apply", "--config", str(config))
        require(apply.returncode == 0, f"apply failed: {apply.stderr}")
        wait(probe.active, options.active_timeout, "Shared group Active on both outputs")
        step("active")

        # 1-2. Crash until the limit; each restart waits at least its backoff.
        for failure, delay in [(1, 1), (2, 2), (3, 4), (4, 8)]:
            pid, killed = probe.kill_root()
            status = wait(probe.status, 10, "status after crash")
            status = wait(lambda: probe.restarted(pid), options.active_timeout,
                          f"automatic restart after failure {failure}")
            elapsed = time.monotonic() - killed
            typed, _ = probe.group(status)
            step("restarted", failure=failure, seconds=round(elapsed, 2),
                 last_error=status["last_error"], restart=typed.get("restart"))
            require(status["last_error"] is None, "crash became a manager-wide error")
            require(elapsed >= delay, f"restart {failure} came before its {delay} s backoff")
            require(typed["restart"]["failures"] == failure, f"failure count {typed['restart']}")
        pid, _ = probe.kill_root()

        def exhausted():
            typed, _ = probe.group(probe.status())
            restart = typed and typed.get("restart")
            return typed if restart and restart["state"] == "exhausted" else None
        typed = wait(exhausted, 30, "restart limit")
        step("exhausted", restart=typed["restart"], error=typed["error"],
             members=typed["members"])
        require(typed["restart"]["failures"] == 5, "five failures in a row")
        require("manager recover" in typed["error"], "fault names its action")
        require(all(m["stage"] == "recovery-required" for m in typed["members"]),
                "members need recovery")
        time.sleep(10)
        _, running = probe.group(probe.status())
        require(running is None, "a group was started after the limit")

        # 3. recover: a fresh start with a fresh counter.
        recover = probe.cli("recover")
        require(recover.returncode == 0, f"recover failed: {recover.stderr}")
        status = wait(probe.active, options.active_timeout, "Active after recover")
        typed, _ = probe.group(status)
        step("recovered", restart=typed.get("restart"), last_error=status["last_error"])
        require(typed.get("restart") is None, "recover keeps the old counter")

        # 4. stop during the backoff cancels the restart.
        pid, _ = probe.kill_root()

        def waiting():
            typed, running = probe.group(probe.status())
            restart = typed and typed.get("restart")
            return typed if running is None and restart and restart["state"] == "waiting" else None
        wait(waiting, 30, "backoff after a crash")
        stop = probe.cli("stop")
        require(stop.returncode == 0, f"stop failed: {stop.stderr}")
        time.sleep(5)
        status = probe.status()
        typed, running = probe.group(status)
        step("stopped", running=running is not None, restart=typed.get("restart"),
             last_error=status["last_error"], stop_stderr=stop.stderr.strip())
        require(running is None, "stop did not cancel the pending restart")
        require(typed.get("restart") is None and status["last_error"] is None,
                "a user stop is shown as a fault")
        print(json.dumps({"ok": True, "unit": unit}))
    except SystemExit:
        # Leave the evidence next to the report before tearing the unit down.
        last = probe.status()
        (temp / "last-status.json").write_text(json.dumps(last, indent=2))
        raise
    finally:
        run("systemctl", "--user", "stop", unit, check=False)
        run("systemctl", "--user", "reset-failed", unit, check=False)
        kwin.terminate()
        try:
            kwin.wait(10)
        except subprocess.TimeoutExpired:
            kwin.kill()
        (temp / "report.json").write_text(json.dumps(report, indent=2))
        if options.keep:
            print(f"kept {temp}", file=sys.stderr)
        else:
            shutil.rmtree(temp, ignore_errors=True)


if __name__ == "__main__":
    main()
