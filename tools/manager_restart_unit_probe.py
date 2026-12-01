#!/usr/bin/python3
"""Isolated probe of the release unit restart policy (decision `manager/release-unit-restart-policy`).

Runs this build's manager as a transient `systemd --user` service named
`wlr-restart-probe-<pid>` with the restart and start-limit properties of
`dist/systemd/wallarium.service`, the standard launcher grammar,
Delegate=yes/DelegateSubgroup=manager, a private HOME and XDG_RUNTIME_DIR and a
headless KWin (`--virtual`, two outputs) as its Wayland display. The installed
service, its Store, its runtime link and the user's compositor are never
touched; signals go only to the MainPID of this probe's own unit.

Scenarios (a Shared group on both virtual outputs):
  a. SIGTERM from a foreign process to the manager: the unit restarts.
  c. SIGKILL of the manager: the unit restarts and recovers the dirty Store.
  b. `systemctl --user stop`: ExecStop succeeds, no restart, Result=success.
  d. SIGKILL five times in a row: the unit ends failed with start-limit-hit.
"""
import argparse
import configparser
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from manager_execstop_probe import (  # noqa: E402
    LAUNCHER, member_stages, require, run, service_recovery, status, wait)

ROOT = Path(__file__).resolve().parent.parent
UNIT_FILE = ROOT / "dist/systemd/wallarium.service"
# Release properties carried over to the transient probe unit. Exec* point at
# the probe's own launcher; ordering and session binding stay out of it.
UNIT_KEYS = ("StartLimitIntervalSec", "StartLimitBurst")
SERVICE_KEYS = ("Type", "KillMode", "Delegate", "DelegateSubgroup", "TimeoutStartSec",
                "TimeoutStopSec", "UMask", "Restart", "RestartSec", "RestartPreventExitStatus")


def release_properties(text):
    """`-p` properties of the release unit for a transient service."""
    parser = configparser.ConfigParser(interpolation=None, strict=True)
    parser.optionxform = str
    parser.read_string(text)
    properties = []
    for section, keys in (("Unit", UNIT_KEYS), ("Service", SERVICE_KEYS)):
        for key in keys:
            require(key in parser[section], f"release unit has no [{section}] {key}")
            properties.append((key, parser[section][key]))
    for action in ("ExecStart", "ExecStop"):
        require(parser["Service"][action].endswith(
            {"ExecStart": " serve", "ExecStop": " stop"}[action]),
            f"release unit {action} is not the launcher contract")
    # The manager restores its saved intent at serve (decisions `manager/serve-starts-saved-intent`, `manager/service-contract-no-execstartpost`).
    require("ExecStartPost" not in parser["Service"], "release unit has an ExecStartPost")
    return properties


def show(unit):
    keys = "LoadState,ActiveState,SubState,Result,MainPID,NRestarts,ExecMainStatus"
    text = run("systemctl", "--user", "show", unit, "-p", keys).stdout
    return dict(line.split("=", 1) for line in text.splitlines() if "=" in line)


def own_pid(unit):
    """MainPID of this probe's unit, checked to live in that unit's cgroup."""
    pid = int(show(unit).get("MainPID", "0"))
    require(pid > 0, f"{unit} has no MainPID")
    cgroup = Path(f"/proc/{pid}/cgroup").read_text()
    require(f"/{unit}/" in cgroup, f"pid {pid} is not in {unit}: {cgroup!r}")
    return pid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", default=str(Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "debug"))
    parser.add_argument("--project", default=str(ROOT / "fixtures/scenes/layered-anchors"))
    parser.add_argument("--active-timeout", type=float, default=120)
    parser.add_argument("--out", help="directory for report.json and journal.txt")
    parser.add_argument("--keep", action="store_true", help="keep the temporary tree")
    options = parser.parse_args()
    properties = release_properties(UNIT_FILE.read_text())
    bins = Path(options.bin_dir).resolve()
    engine = bins / "wallarium"
    for name in ("wallarium", "wlr-shader-worker", "wlr-script-worker"):
        require((bins / name).is_file(), f"missing {bins / name}")
    tag = f"wlr-restart-probe-{os.getpid()}"
    unit = f"{tag}.service"
    # Leave room for the worker socket under HOME/.local/state/wallarium-store.
    temp = Path(tempfile.mkdtemp(prefix="wlr-restart-"))
    out = Path(options.out).resolve() if options.out else temp
    out.mkdir(parents=True, exist_ok=True)
    home = temp / "home"
    (home / ".config/wallarium").mkdir(parents=True, mode=0o700)
    (home / "bin").mkdir(mode=0o700)
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()[:8]
    state = home / ".local/state/wallarium-store" / boot
    launcher = home / "bin/wallarium-session"
    launcher.write_text(LAUNCHER.format(engine=engine, unit=unit))
    launcher.chmod(0o700)
    outputs = ["Virtual-0", "Virtual-1"]
    assignment = {"project": options.project, "fps": 30,
                  "shader_worker": str(bins / "wlr-shader-worker"),
                  "script_worker": str(bins / "wlr-script-worker"),
                  "audio": {"volume": 0}}
    desired = {"version": 2, "assignments": [dict(assignment, output=o) for o in outputs],
               "groups": [{"id": "desk", "members": outputs}]}
    (home / ".config/wallarium/desired.json").write_text(json.dumps(desired))
    socket = f"{tag}-kwin"
    xdg = {name: str(temp / "xdg" / name.lower()) for name in (
        "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR")}
    for path in xdg.values():
        Path(path).mkdir(parents=True, mode=0o700)
    runtime = xdg["XDG_RUNTIME_DIR"]
    require(runtime != os.environ.get("XDG_RUNTIME_DIR"), "runtime directory not isolated")
    # Only the user manager's own directory is shared, for `systemctl --user`.
    Path(runtime, "systemd").symlink_to(Path(os.environ["XDG_RUNTIME_DIR"], "systemd"))
    kwin_env = {key: value for key, value in os.environ.items()
                if key not in ("WAYLAND_DISPLAY", "DISPLAY", "NIRI_SOCKET")} | xdg
    kwin = subprocess.Popen(
        ["kwin_wayland", "--virtual", "--output-count", "2", "--width", "640",
         "--height", "360", "--socket", socket, "--no-lockscreen", "--no-global-shortcuts"],
        env=kwin_env, stdout=subprocess.DEVNULL, stderr=(temp / "kwin.log").open("w"))
    both_active = {o: "Active" for o in outputs}
    began = time.time()
    report = {"unit": unit, "properties": dict(properties), "scenarios": []}

    def record(name, **facts):
        entry = {"scenario": name} | facts
        report["scenarios"].append(entry)
        print(json.dumps(entry), flush=True)

    def start():
        args = ["systemd-run", "--user", f"--unit={unit}", "--quiet"]
        for key, value in properties:
            args += ["-p", f"{key}={value}"]
        args += ["-p", f"ExecStop={launcher} stop",
                 f"--setenv=HOME={home}", f"--setenv=WAYLAND_DISPLAY={socket}",
                 f"--setenv=XDG_RUNTIME_DIR={runtime}", "--setenv=NIRI_SOCKET=",
                 str(launcher), "serve"]
        run(*args)

    def active(pid_other_than=None):
        shown = show(unit)
        pid = int(shown.get("MainPID", "0"))
        if shown.get("ActiveState") != "active" or pid == 0 or pid == pid_other_than:
            return None
        current = status(engine, state)
        if member_stages(current) != both_active:
            return None
        return shown | {"service_recovery": service_recovery(current)}

    def crash(name, signum, restarts):
        pid = own_pid(unit)
        killed = time.monotonic()
        if signum == signal.SIGTERM:
            # A foreign sender: neither systemd, nor the parent, nor the kernel.
            run("/usr/bin/kill", "-TERM", str(pid))
        else:
            os.kill(pid, signum)
        after = wait(lambda: active(pid), options.active_timeout,
                     f"{name}: unit restarted with the group Active")
        recovery = after.pop("service_recovery")
        record(name, killed_pid=pid, new_pid=int(after["MainPID"]),
               seconds=round(time.monotonic() - killed, 2), unit=after,
               automatic_supported=recovery.get("automatic_supported"),
               previous_scope_extinct=recovery.get("previous_scope_extinct"))
        require(int(after["NRestarts"]) == restarts, f"{name}: NRestarts {after['NRestarts']}")
        require(recovery.get("automatic_supported") is True,
                f"{name}: service recovery unsupported: {recovery.get('unsupported_reason')}")

    try:
        wait(lambda: Path(runtime, socket).exists(), 20, "headless KWin socket")
        start()
        first = wait(active, options.active_timeout, "first start with the group Active")
        recovery = first.pop("service_recovery")
        record("start", unit=first, automatic_supported=recovery.get("automatic_supported"),
               unsupported_reason=recovery.get("unsupported_reason"))
        require(recovery.get("automatic_supported") is True,
                f"Restart policy not admitted: {recovery.get('unsupported_reason')}")

        crash("a-foreign-sigterm", signal.SIGTERM, 1)
        crash("c-sigkill", signal.SIGKILL, 2)

        pid = own_pid(unit)
        stopped = run("systemctl", "--user", "stop", unit, check=False)
        right_after = show(unit)
        time.sleep(8)  # four RestartSec periods: a restart would have come
        later = show(unit)
        record("b-systemctl-stop", pid=pid, systemctl_stop=stopped.returncode,
               right_after=right_after, after_8s=later)
        require(stopped.returncode == 0, f"systemctl stop failed: {stopped.stderr}")
        # A failed stop keeps the transient unit loaded as failed; a collected
        # unit (not-found) or inactive with Result=success is a clean stop.
        require(right_after.get("ActiveState") == "inactive"
                and right_after.get("Result", "success") == "success",
                f"stop did not end cleanly: {right_after}")
        require(later.get("ActiveState") == "inactive", f"unit came back: {later}")
        require(not Path(f"/proc/{pid}").exists(), "manager outlived the stop")

        start()
        wait(active, options.active_timeout, "start before the crash loop")
        kills = []
        for attempt in range(1, 6):
            pid = own_pid(unit)
            os.kill(pid, signal.SIGKILL)
            kills.append({"attempt": attempt, "pid": pid,
                          "at": round(time.time() - began, 2)})
            if attempt < 5:
                # Each crash hits a fully started service (intent restored,
                # group Active): `status` alone also answers offline, so it
                # would not tell a started manager from one still starting.
                wait(lambda previous=pid: active(previous), options.active_timeout,
                     f"restart after crash {attempt}")

        def given_up():
            shown = show(unit)
            return shown if shown.get("ActiveState") == "failed" else None
        final = wait(given_up, 30, "unit failed after the crash loop")
        time.sleep(4)
        final_later = show(unit)
        record("d-crash-loop", kills=kills, unit=final, after_4s=final_later)
        require(final.get("Result") == "start-limit-hit", f"result {final.get('Result')}")
        require(final_later.get("ActiveState") == "failed", "unit left failed state")
        print(json.dumps({"ok": True, "unit": unit}))
    finally:
        run("systemctl", "--user", "stop", unit, check=False)
        run("systemctl", "--user", "reset-failed", unit, check=False)
        kwin.terminate()
        try:
            kwin.wait(10)
        except subprocess.TimeoutExpired:
            kwin.kill()
        journal = run("journalctl", "--user", "--no-pager", "-o", "short-precise",
                      "--since", f"@{began - 1:.0f}", "-u", unit, check=False).stdout
        (out / "journal.txt").write_text(journal)
        (out / "report.json").write_text(json.dumps(report, indent=2))
        if options.keep:
            print(f"kept {temp}", file=sys.stderr)
        else:
            shutil.rmtree(temp, ignore_errors=True)


if __name__ == "__main__":
    main()
