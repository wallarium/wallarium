#!/usr/bin/python3
"""Live contained-Web cgroup probe: a real delegated user unit on cgroup2.

Runs each live wlr-web test of `cef_contained::live_tests` (TESTS) as the main
process of its own transient `systemd-run --user` service with
Delegate=yes and DelegateSubgroup=manager, a private XDG_RUNTIME_DIR and a
private state directory. The test drives the production path of contained Web
(`cef_contained::Scope` over `wlr_process::cgroup`: ServiceDelegation::probe,
Group::create with the browser limits, admit_on_exec, spawn, verify, kill,
remove_empty) with a harmless child: `/bin/sh` that reads its own cgroup as its
first command, leaves a `/bin/sleep` grandchild and execs `/bin/sleep`.
CEF is not needed: the browser only adds what runs inside the group. The second
test rewrites the group's view limits (Scope::apply, Scope::usage) and reads
the kernel files back.

Checked here, outside the unit: the group lies directly under this probe's own
`<unit>.service` beside `manager`; the child was in the group after exec and at
its first command, so was the grandchild; cgroup.kill killed both; the group
directory is gone; afterwards the unit is unloaded, its cgroup is gone, and
neither recorded PID is alive in it. Only this probe's units are stopped and
reset, by their exact names; processes are never signalled by name or pattern.
The installed wallpaper service is never touched.

Building the test binary is heavy and goes through tools/heavy.sh.
Pass --test-binary to skip it.
"""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
LIFECYCLE = ("cef_contained::live_tests::"
             "live_contained_scope_admits_before_exec_kills_the_subtree_and_removes_the_group")
LIMITS = "cef_contained::live_tests::live_contained_scope_rewrites_view_limits"
TESTS = (LIFECYCLE, LIMITS)
MARK = "WLR_WEB_CONTAINED_PROBE "
LIVE_SERVICE = "wallarium.service"


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def run(*args, check=True, timeout=None):
    return subprocess.run(args, check=check, capture_output=True, text=True, timeout=timeout)


def build_test_binary():
    result = subprocess.run([str(ROOT / "tools/heavy.sh"), "cargo", "test", "-j", "4", "-p", "wlr-web",
                             "--lib", "--no-run", "--message-format=json"], cwd=ROOT,
                            check=True, capture_output=True, text=True)
    binaries = []
    for line in result.stdout.splitlines():
        message = json.loads(line)
        target = message.get("target", {})
        if (message.get("reason") == "compiler-artifact" and target.get("name") == "wlr_web"
                and "lib" in target.get("kind", []) and message.get("profile", {}).get("test")):
            binaries.append(message["executable"])
    require(len(binaries) == 1, f"expected one wlr-web lib test binary, got {binaries}")
    return Path(binaries[0])


def unit_show(unit):
    text = run("systemctl", "--user", "show", unit, "-p",
               "LoadState,ActiveState,Result", check=False).stdout
    return dict(line.split("=", 1) for line in text.splitlines() if "=" in line)


def alive_in(pid, service):
    try:
        membership = Path(f"/proc/{pid}/cgroup").read_text()
    except (FileNotFoundError, ProcessLookupError):
        return False
    return any(line.startswith(f"0::{service}") for line in membership.splitlines())


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--test-binary", help="prebuilt wlr-web lib test binary")
    parser.add_argument("--keep", action="store_true", help="keep the temporary directory")
    options = parser.parse_args()
    binary = Path(options.test_binary) if options.test_binary else build_test_binary()
    require(binary.is_file(), f"missing {binary}")
    binary = binary.resolve()

    tag = f"wlr-web-contained-probe-{os.getpid()}-{secrets.token_hex(4)}"
    temp = Path(tempfile.mkdtemp(prefix=f"{tag}-"))
    units = []
    report = {"tests": {}}
    try:
        for index, test in enumerate(TESTS):
            unit = f"{tag}-{index}.service"
            units.append(unit)
            entry = report["tests"][test] = {"unit": unit}
            facts = run_test(binary, test, unit, temp / str(index), entry)
            check_topology(facts, unit)
            if test == LIFECYCLE:
                check_lifecycle(facts)
            else:
                check_limits(facts)
            entry["after"] = check_unit_gone(unit, facts)
        report["ok"] = True
    finally:
        # Only this probe's units, by their exact names.
        for unit in units:
            run("systemctl", "--user", "stop", unit, check=False)
            run("systemctl", "--user", "reset-failed", unit, check=False)
        print(json.dumps(report, indent=2))
        if options.keep:
            print(f"kept {temp}")
        else:
            shutil.rmtree(temp, ignore_errors=True)


def run_test(binary, test, unit, directory, entry):
    """Runs one live test as the main process of its own delegated unit and
    returns the single probe record it printed."""
    require(unit != LIVE_SERVICE, "probe unit must not be the live service")
    runtime = directory / "runtime"
    state = directory / "state"
    directory.mkdir(mode=0o700)
    for path in (runtime, state):
        path.mkdir(mode=0o700)
    require(str(runtime) != os.environ.get("XDG_RUNTIME_DIR"), "runtime directory not isolated")
    command = ["systemd-run", "--user", f"--unit={unit}", "--quiet", "--pipe", "--wait",
               "-p", "Type=exec", "-p", "Delegate=yes", "-p", "DelegateSubgroup=manager",
               "-p", "KillMode=control-group", "-p", "Restart=no", "-p", "UMask=0077",
               "-p", "RuntimeMaxSec=60", "-p", "TimeoutStopSec=10",
               f"--setenv=XDG_RUNTIME_DIR={runtime}",
               f"--setenv=WLR_WEB_CONTAINED_PROBE_STATE={state}",
               str(binary), "--exact", test, "--ignored", "--nocapture", "--test-threads=1"]
    entry["command"] = " ".join(command)
    began = time.monotonic()
    result = subprocess.run(command, capture_output=True, text=True, timeout=90,
                            stdin=subprocess.DEVNULL)
    entry["unit_seconds"] = round(time.monotonic() - began, 3)
    entry["unit_exit"] = result.returncode
    # libtest prints the test name on the same line before captured output.
    lines = [line[line.index(MARK):] for line in result.stdout.splitlines() if MARK in line]
    if result.returncode != 0 or len(lines) != 1 or "1 passed" not in result.stdout:
        print(result.stdout)
        print(result.stderr)
    require(result.returncode == 0, f"{test}: unit test exited {result.returncode}")
    require("1 passed" in result.stdout, f"{test}: the live test did not run")
    require(len(lines) == 1, f"{test}: missing live probe record")
    facts = json.loads(lines[0][len(MARK):])
    entry["inside"] = facts
    return facts


def check_topology(facts, unit):
    """The browser group was a sibling of `manager` in this probe's own unit."""
    service = facts["group"].rsplit("/", 1)[0]
    name = facts["group"].rsplit("/", 1)[1]
    require(service.endswith(f"/{unit}"), f"not this probe's unit: {facts['group']}")
    require(re.fullmatch(r"wlr-web-[0-9a-f]{32}\.scope", name),
            f"unexpected group name {name}")
    if "own" in facts:
        require(facts["service"] == service and facts["own"] == f"{service}/manager",
                f"not this probe's delegated topology: {facts['own']}")


def check_lifecycle(facts):
    for key in ("child_cgroup_after_spawn", "child_cgroup_first_command",
                "grandchild_cgroup"):
        require(facts[key] == facts["group"], f"{key} = {facts[key]}")
    require(facts["populated_before_stop"] == "populated 1", "group was not populated")
    require(facts["child_status"] == "signal: 9 (SIGKILL)", facts["child_status"])
    require(facts["grandchild_exited"] is True, "grandchild survived")
    require(facts["group_removed"] is True, "group directory left behind")
    require(facts["service_dirs_after"] == ["manager"], "service subtree not clean")


def check_limits(facts):
    one, three = facts["one"], facts["three"]
    require(three[0] > one[0] and three[1] > one[1], f"three views do not raise: {facts}")


def check_unit_gone(unit, facts):
    """After the unit: unloaded, its cgroup gone, recorded PIDs not alive in it."""
    service = facts["group"].rsplit("/", 1)[0]
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and unit_show(unit).get("LoadState") != "not-found":
        time.sleep(0.2)
    shown = unit_show(unit)
    cgroup = Path("/sys/fs/cgroup") / service.lstrip("/")
    survivors = [pid for pid in (facts.get("child_pid"), facts.get("grandchild_pid"))
                 if pid is not None and alive_in(pid, service)]
    require(shown.get("LoadState") == "not-found", f"unit kept loaded: {shown}")
    require(not cgroup.exists(), f"service cgroup left behind: {cgroup}")
    require(not survivors, f"processes alive in the probe service: {survivors}")
    return {"unit": shown, "service_cgroup_exists": cgroup.exists(), "survivors": survivors}


if __name__ == "__main__":
    main()
