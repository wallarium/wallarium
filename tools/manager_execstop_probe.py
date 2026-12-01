#!/usr/bin/python3
"""Isolated Shared ExecStop probe (backlog 1/27): a real delegated user unit.

Runs this build's manager as a transient `systemd --user` service with a
serve/stop launcher (no ExecStartPost, decision `manager/service-contract-no-execstartpost`),
Delegate=yes/DelegateSubgroup=manager, a private HOME and a headless KWin
(`--virtual`, two outputs) as its Wayland display. The installed service, its Store and the user's compositor are never touched.

Checks: service_recovery is supported, the Shared group becomes Active on both
outputs, `systemctl --user stop` runs ExecStop `manager quiesce` to a clean
certificate (status 0, unit inactive, not failed), the Store is saved with
runtime_active=false, and a second start is an ordinary start (no recovery).

`--unplug` disables Virtual-1 after the group is Active (the member unbinds
after its commit, decision `manager/shared-execstop-certificate`). `--change-assignment` (backlog C14, decision
`manager/pending-missing-monitor-desired`) runs each cycle as: both outputs Active with the current assignment and
a clean stop; then Virtual-1 disabled and its assignment changed (fps
alternates 30/24), so a whole service run keeps that member's transaction
pending with new intent: ExecStop must still certify, the Store must keep the
new desired with runtime_active=false and the old confirmed; then Virtual-1
enabled again and the next ordinary start must confirm exactly the new
assignment.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
LAUNCHER = r"""#!/bin/sh
set -eu
engine='{engine}'
state="$HOME/.local/state/wallarium-store/$(cut -c1-8 /proc/sys/kernel/random/boot_id)"
intent="$HOME/.local/state/wallarium"
unset WLR_PRESENT_TRACE WLR_SCENE_AUDIO_TRACE
case "${{1:-start}}" in
  serve) mkdir -p "$HOME/.local/state/wallarium-store"; exec "$engine" manager serve --state-dir "$state" --intent-dir "$intent" ;;
  stop) exec "$engine" manager quiesce --state-dir "$state" ;;
  start)
    systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE NIRI_SOCKET
    exec systemctl --user start {unit} ;;
  *) echo 'usage: wallarium-session [start|serve|stop]' >&2; exit 2 ;;
esac
"""
# Another text and layout with the same command contract (decisions `groups/service-attestation-by-contract`,
# 708): the attestation checks the unit commands, the file's protection and
# the actual processes, never the launcher's wording.
ALT_LAUNCHER = r"""#!/bin/sh
# Alternative launcher: same serve/stop contract, different text.
bin='{engine}'
dir="$HOME/.local/state/wallarium-store"
state="$dir/$(cut -c1-8 /proc/sys/kernel/random/boot_id)"
if [ "$1" = serve ]; then
  mkdir -p "$dir"
  exec "$bin" manager serve --state-dir "$state" \
    --intent-dir "$HOME/.local/state/wallarium"
elif [ "$1" = stop ]; then
  exec "$bin" manager quiesce --state-dir "$state"
fi
exit 2
"""


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def run(*args, check=True, env=None):
    return subprocess.run(args, check=check, capture_output=True, text=True, env=env)


def status(engine, state):
    result = run(engine, "manager", "status", "--state-dir", str(state), check=False)
    if result.returncode != 0:
        return None
    return json.loads(result.stdout)


def headless_kwin(temp, tag):
    """Private XDG tree under `temp` and a headless two-output KWin in it.

    Returns (socket name, XDG environment, KWin process). KWin and kscreen
    persist output layout, caches and config under XDG directories; all of it
    stays inside the temporary probe tree. The runtime directory is private
    too: the KWin socket lives there, and a probe manager publishes its control
    link (`publish_runtime_link`) there, so it can never take the place of the
    user's live manager in discovery. Only the user manager's own directory is
    shared: the manager's `systemctl --user show` reaches systemd through
    `$XDG_RUNTIME_DIR/systemd/private` (the attestation itself pins
    /run/user/UID/systemd directly).
    """
    socket = f"{tag}-kwin"
    xdg = {name: str(temp / "xdg" / name.lower()) for name in (
        "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR")}
    for path in xdg.values():
        Path(path).mkdir(parents=True, mode=0o700)
    runtime = xdg["XDG_RUNTIME_DIR"]
    require(runtime != os.environ.get("XDG_RUNTIME_DIR"), "runtime directory not isolated")
    Path(runtime, "systemd").symlink_to(Path(os.environ["XDG_RUNTIME_DIR"], "systemd"))
    kwin_env = {key: value for key, value in os.environ.items()
                if key not in ("WAYLAND_DISPLAY", "DISPLAY", "NIRI_SOCKET")} | xdg
    kwin = subprocess.Popen(
        ["kwin_wayland", "--virtual", "--output-count", "2", "--width", "640",
         "--height", "360", "--socket", socket, "--no-lockscreen", "--no-global-shortcuts"],
        env=kwin_env, stdout=subprocess.DEVNULL, stderr=(temp / "kwin.log").open("w"))
    return socket, xdg, kwin


# Legacy member stages and their control protocol v1 wire names.
STAGES = {"active": "Active", "waiting-for-output": "Waiting"}


def service_recovery(current):
    return current["diagnostics"]["service_recovery"]


def unit_show(unit):
    text = run("systemctl", "--user", "show", unit, "-p",
               "LoadState,ActiveState,SubState,Result,ExecMainStatus").stdout
    return dict(line.split("=", 1) for line in text.splitlines() if "=" in line)


def kscreen(socket, xdg, command):
    # In-process KWayland backend: talks only to the headless KWin socket.
    env = dict(os.environ, WAYLAND_DISPLAY=socket, KSCREEN_BACKEND_INPROCESS="1",
               KSCREEN_BACKEND="KWayland") | xdg
    run("kscreen-doctor", command, env=env)


def wait(predicate, timeout, what):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    raise SystemExit(f"FAIL: timed out waiting for {what}")


def member_stages(current):
    if not current:
        return {}
    return {row["name"]: STAGES.get(row["stage"], row["stage"])
            for row in current["outputs"]}


def assignment_fps(document, output):
    return next(item.get("fps") for item in document["assignments"]
                if item["output"] == output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", default=str(Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "debug"))
    parser.add_argument("--project", default=str(ROOT / "fixtures/scenes/layered-anchors"))
    parser.add_argument("--cycles", type=int, default=2)
    parser.add_argument("--active-timeout", type=float, default=120)
    parser.add_argument("--unplug", action="store_true",
                        help="disable Virtual-1 in the headless KWin before each stop")
    parser.add_argument("--change-assignment", action="store_true",
                        help="start with Virtual-1 disabled and its assignment changed "
                             "(pending intent for an absent output, backlog C14)")
    parser.add_argument("--alt-launcher", action="store_true",
                        help="use a launcher with different text and layout but the "
                             "same serve/stop contract (decisions `groups/service-attestation-by-contract`, `manager/service-contract-no-execstartpost`)")
    parser.add_argument("--keep", action="store_true", help="keep the temporary HOME")
    options = parser.parse_args()
    bins = Path(options.bin_dir).resolve()
    engine = bins / "wallarium"
    for name in ("wallarium", "wlr-shader-worker", "wlr-script-worker"):
        require((bins / name).is_file(), f"missing {bins / name}")
    tag = f"wlr-execstop-probe-{os.getpid()}"
    unit = f"{tag}.service"
    # Leave room for the worker socket under HOME/.local/state/wallarium-store.
    temp = Path(tempfile.mkdtemp(prefix="wlr-stop-"))
    home = temp / "home"
    install = home / ".local/share/wallarium/install.json"
    install.parent.mkdir(parents=True, mode=0o700)
    (home / "bin").mkdir(mode=0o700)
    boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()[:8]
    state = home / ".local/state/wallarium-store" / boot
    launcher = home / "bin/wallarium-session"
    template = ALT_LAUNCHER if options.alt_launcher else LAUNCHER
    launcher.write_text(template.format(engine=engine, unit=unit))
    launcher.chmod(0o700)
    install.write_text(json.dumps({
        "version": 1, "service_unit": unit, "engine": str(engine), "launcher": str(launcher),
        "workers": {"shader": str(bins / "wlr-shader-worker"), "script": str(bins / "wlr-script-worker")},
    }))
    outputs = ["Virtual-0", "Virtual-1"]
    assignment = {"project": options.project, "fps": 30, "audio": {"volume": 0}}
    config = home / "desired.json"

    def write_desired(fps_second):
        assignments = [dict(assignment, output=output) for output in outputs]
        assignments[1]["fps"] = fps_second
        config.write_text(json.dumps({"version": 10, "assignments": assignments}))
    write_desired(assignment["fps"])
    socket, xdg, kwin = headless_kwin(temp, tag)
    runtime = xdg["XDG_RUNTIME_DIR"]
    report = {"unit": unit, "stops": []}
    both_active = {outputs[0]: "Active", outputs[1]: "Active"}
    second_waiting = {outputs[0]: "Active", outputs[1]: "Waiting"}

    def start(expect, apply=False):
        # Seed or change intent through apply. Later starts use the saved intent.
        run("systemd-run", "--user", f"--unit={unit}", "--quiet",
            "-p", "Type=exec", "-p", "Delegate=yes", "-p", "DelegateSubgroup=manager",
            "-p", "KillMode=control-group", "-p", "Restart=no", "-p", "UMask=0077",
            "-p", "TimeoutStartSec=45", "-p", "TimeoutStopSec=15",
            "-p", f"ExecStop={launcher} stop",
            f"--setenv=HOME={home}", f"--setenv=XDG_DATA_HOME={home / '.local/share'}",
            f"--setenv=WAYLAND_DISPLAY={socket}",
            f"--setenv=XDG_RUNTIME_DIR={runtime}",
            "--setenv=NIRI_SOCKET=", str(launcher), "serve")
        if apply:
            wait(lambda: status(engine, state), 30, "manager status")
            run(str(engine), "manager", "apply", "--state-dir", str(state), "--config",
                str(config))

        def reached():
            current = status(engine, state)
            return current if member_stages(current) == expect else None
        current = wait(reached, options.active_timeout, f"Shared member stages {expect}")
        if expect == both_active:
            processes = [row["process"] for row in current["outputs"]]
            require(all(process["kind"] == "shared" for process in processes)
                    and len({process["id"] for process in processes}) == 1,
                    "active outputs must use one Shared process")
        recovery = service_recovery(current)
        require(recovery["automatic_supported"] is True,
                f"service_recovery unsupported: {recovery.get('unsupported_reason')}")
        require(recovery["previous_scope_extinct"] is False,
                "start after a clean quiesce must not be a recovery")
        return current

    def stop(kind):
        invocation = run("systemctl", "--user", "show", unit, "-p", "InvocationID",
                         "--value").stdout.strip()
        require(len(invocation) == 32, "missing unit invocation")
        since = f"@{time.time() - 1:.0f}"
        began = time.monotonic()
        stopped = run("systemctl", "--user", "stop", unit, check=False)
        elapsed = time.monotonic() - began
        shown = unit_show(unit)

        def journal():
            # systemd's own messages about this invocation, plus launcher output
            # since the stop. journald can lose the unit metadata of the
            # short-lived ExecStop client, so its lines are matched by
            # identifier, time and this probe's output names instead.
            unit_lines = run("journalctl", "--user", "--no-pager", "-o", "cat",
                             f"USER_INVOCATION_ID={invocation}", "+",
                             f"_SYSTEMD_INVOCATION_ID={invocation}",
                             check=False).stdout.splitlines()
            client = run("journalctl", "--user", "--no-pager", "-o", "cat", "--since", since,
                         "SYSLOG_IDENTIFIER=wallarium-session",
                         check=False).stdout.splitlines()
            return unit_lines, [line for line in client if outputs[0] in line
                                or "quiesce" in line]
        saved = json.loads((state / "manager.json").read_text())
        mark = f'"revision":{saved.get("revision")}'
        unit_lines, client = [], []
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:  # journald may lag behind the stop job
            unit_lines, client = journal()
            if any(line.startswith("Stopped ") for line in unit_lines) and any(
                    mark in line or "quiesce" in line for line in client):
                break
            time.sleep(0.2)
        # Informational: this stop's certificate names the saved Store revision.
        certificate = [line for line in client if '"quiescent":true' in line and mark in line]
        failed = [line for line in unit_lines + client
                  if "Control process exited" in line or "refused quiesce" in line
                  or "Failed with result" in line or "did not" in line]
        entry = {"kind": kind, "stop_seconds": round(elapsed, 3),
                 "systemctl_stop": stopped.returncode, "unit_after_stop": shown,
                 "certificate": certificate[-1:], "failures": failed,
                 "store_runtime_active": saved.get("runtime_active"),
                 "store_revision": saved.get("revision"),
                 "store_enabled": saved.get("enabled")}
        report["stops"].append(entry)
        print(json.dumps(entry), flush=True)
        require(stopped.returncode == 0, "systemctl stop failed")
        require(shown.get("ActiveState") == "inactive"
                and shown.get("Result", "success") == "success",
                f"unit not cleanly inactive: {shown}")
        require(not failed, f"ExecStop failed: {failed}")
        # A failed ExecStop leaves the transient unit loaded as failed; a
        # collected unit with Result=success proves ExecStop exited 0, which
        # the quiesce client does only after a verified certificate and the
        # manager's own exit. The journal line itself can lag or lose its
        # unit metadata, so it is reported, not required.
        require(shown.get("LoadState") == "not-found", f"unit kept loaded: {shown}")
        require(saved.get("runtime_active") is False, "Store still runtime_active")
        require(sorted(saved.get("enabled", [])) == sorted(outputs), "enabled intent lost")
        return saved

    def change_cycle(cycle):
        old_fps, new_fps = (30, 24) if cycle % 2 == 0 else (24, 30)
        write_desired(old_fps)
        start(both_active, apply=True)
        saved = stop("both-active")
        require(assignment_fps(saved["confirmed"], outputs[1]) == old_fps,
                "old assignment not confirmed before the change")
        kscreen(socket, xdg, "output.Virtual-1.disable")
        write_desired(new_fps)
        start(second_waiting, apply=True)
        saved = stop("absent-changed")
        require(assignment_fps(saved["desired"], outputs[1]) == new_fps,
                "new assignment not saved as desired")
        require(assignment_fps(saved["confirmed"], outputs[1]) == old_fps,
                "a never-presented assignment must not be confirmed")
        kscreen(socket, xdg, "output.Virtual-1.enable")
        start(both_active)
        saved = stop("returned")
        require(assignment_fps(saved["confirmed"], outputs[1]) == new_fps,
                "the returned monitor did not confirm the new assignment")

    try:
        wait(lambda: Path(runtime, socket).exists(), 20, "headless KWin socket")
        for cycle in range(options.cycles):
            if options.change_assignment:
                change_cycle(cycle)
                continue
            start(both_active, apply=cycle == 0)
            if options.unplug:
                kscreen(socket, xdg, "output.Virtual-1.disable")
                wait(lambda: member_stages(status(engine, state)) == second_waiting, 30,
                     "unplugged member Waiting")
            stop("unplugged" if options.unplug else "both-active")
            if options.unplug:
                kscreen(socket, xdg, "output.Virtual-1.enable")
        print(json.dumps({"ok": True, "unit": unit, "cycles": options.cycles,
                          "stops": len(report["stops"])}))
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
