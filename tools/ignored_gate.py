#!/usr/bin/env python3
"""Ignored tests (`#[ignore]`) on the train gate.

Every `#[ignore]` test under `crates/` falls into exactly one group by its
reason string, the `WLR_*` variables its body reads and the helpers it calls.
Some groups run on this host at the train gate; the rest are listed with the
reason they do not (decision `process/ignored-tests-gate`).

Subcommands:
  inventory [-v] [--json]
           Counts per group (-v: every test; --json: machine-readable).
           Exit 1 when a test is unclassified.
  verify   Build the test binaries and list (never run) the ignored tests of
           the runnable groups; fail when a classified test is not found by its
           filter. Heavy: takes one slot through `tools/heavy.sh`.
  run [--group G ...] [--cef-runtime DIR] [--dry-run]
           Run the runnable groups (default: all) through
           `tools/heavy.sh --exclusive`. Only at the train gate.

Runnable groups:
  gpu                Vulkan only; nextest with `--features wlr-app/bench`.
  gpu-shader-worker  Vulkan plus WLR_SHADER_WORKER = the debug wlr-shader-worker.
  vaapi              FFmpeg with libx264 and VA-API H.264 decode; WLR_VIDEO_HWDEC_BIN =
                     the debug wlr-video-hwdec.
  ffmpeg             System FFmpeg/ffprobe with libx264, no VA-API; Vulkan when the test renders.
  script-worker      WLR_SCRIPT_WORKER_BIN / WLR_APP_SCRIPT_WORKER = the debug
                     wlr-script-worker; one test at a time.
  cef                WLR_CEF_RUNTIME from --cef-runtime or the install record;
                     WLR_CEF_HELPER = the debug wlr-cef-helper; --test-threads 1.
  kernel-scope       cgroup2 tests, each as the main process of a transient
                     `Delegate=yes`, `DelegateSubgroup=manager` user unit named
                     `wlr-owned-scope-test-<pid>` (never the live service).
  audio              isolated PipeWire in user unit `wlr-audio-test-<pid>`; tests
                     use its Pulse socket and null sink with `--test-threads 1`.

On this host run Python tools with /usr/bin/python3.
"""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package as pkg  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
FEATURES = "wlr-app/bench"
DEFAULT_HEAVY_TIMEOUT = "60m"
UNIT_MAX_SECONDS = 300
# Leave room for the exclusive slot queue and DEFAULT_HEAVY_TIMEOUT if the gate dies.
AUDIO_UNIT_MAX_SECONDS = 7200


@dataclasses.dataclass(frozen=True)
class Group:
    name: str
    runnable: bool
    why: str
    env: tuple[str, ...] = ()


GROUPS = {g.name: g for g in (
    Group("gpu", True, "Vulkan GPU only; bench tests need --features wlr-app/bench"),
    Group("gpu-shader-worker", True, "Vulkan GPU and the matched wlr-shader-worker",
          ("WLR_SHADER_WORKER",)),
    Group("vaapi", True, "FFmpeg with libx264, VA-API H.264 decode and the matched wlr-video-hwdec",
          ("WLR_VIDEO_HWDEC_BIN",)),
    Group("ffmpeg", True,
          "system FFmpeg/ffprobe with libx264, no VA-API; Vulkan when the test renders"),
    Group("script-worker", True, "CPU, the matched wlr-script-worker; serial",
          ("WLR_SCRIPT_WORKER_BIN", "WLR_APP_SCRIPT_WORKER")),
    Group("kernel-scope", True,
          "cgroup2 in an isolated delegated user unit (systemd-run), never the live service",
          ("WLR_MANAGER_SCOPE_FIXTURE",)),
    Group("helper", False,
          "child-process helper of another ignored test; its parent runs it"),
    Group("probe", False,
          "runs inside a delegated unit under its own tools/*_probe.py, which owns the state dir"),
    Group("measurement", False,
          "measurement or benchmark: prints figures, no pass/fail; its report runs it in release"),
    Group("cef", True,
          "pinned CEF135 runtime from --cef-runtime or the install record, debug wlr-cef-helper "
          "from this run; serial under the exclusive slot",
          ("WLR_CEF_RUNTIME", "WLR_CEF_HELPER")),
    Group("cef-audio", False, "CEF plus an isolated sound server sink; not runnable yet"),
    Group("dmabuf", False,
          "CEF on the DMA-BUF frame path: a render node that renders to LINEAR DMA-BUF "
          "(Mesa); this host's NVIDIA GPU cannot, and such a test fails there explicitly"),
    Group("audio", True,
          "own PipeWire, pipewire-pulse and WirePlumber in a transient user unit; "
          "no devices or session D-Bus, tests use its socket and null sink",
          ("WLR_AUDIO_TEST_SINK",)),
    Group("libplacebo", False,
          "FFmpeg's libplacebo filter with a working Vulkan device; on this host every Vulkan "
          "allocation in the ReBAR memory type fails and the filter cannot start"),
    Group("desktop", False,
          "needs a live X server or Wayland compositor; the gate never touches the user's desktop"),
    Group("local-content", False,
          "reads the user's local Steam/Workshop content or private originals, which are "
          "not in git; compat_run covers the corpus"),
    Group("appointment", False,
          "per-test evidence contract (fresh output dirs, pinned inputs/ELF, external "
          "wall/RSS guard) with its own driver"),
    Group("unclassified", False, "no rule matched: add a rule to tools/ignored_gate.py"),
)}

PROVIDED_ENV = {v for g in GROUPS.values() if g.runnable for v in g.env}

IGNORE = re.compile(r'^\s*#\[ignore(?:\s*=\s*"((?:[^"\\]|\\.)*)")?\]')
FN = re.compile(r'\bfn\s+(\w+)')
ENV = re.compile(r'"(WLR_[A-Z0-9_]+)"')
REASON_ENV = re.compile(r'\bWLR_[A-Z0-9_]+')
SHADER_WORKER_HELPER = re.compile(r'\bworker\(\)')

# Strong markers of a per-test evidence contract.
APPOINTMENT = re.compile(r'(?i:appoint|evidence|fresh|\bbind)|\bRoot\b|\bSHA(256)?\b|procfd')
LOCAL = re.compile(r'Steam|Workshop|corpus|Rick|private|local real|local Scene|receipt|original',
                   re.I)
# A REAL_SINK is a real output device (an appointment), not local content.
LOCAL_ENV = re.compile(r'CORPUS|PROJECT|ASSETS|REAL_(?!SINK)|_SOURCE|LOCAL_C')


@dataclasses.dataclass
class IgnoredTest:
    package: str
    path: str
    line: int
    name: str
    reason: str
    env: tuple[str, ...]
    calls_shader_worker: bool
    group: str = "unclassified"


def _body(lines: list[str], start: int) -> str:
    depth, opened, out = 0, False, []
    for line in lines[start:]:
        out.append(line)
        depth += line.count("{") - line.count("}")
        opened = opened or "{" in line
        if opened and depth <= 0:
            break
    return "\n".join(out)


def scan_source(package: str, path: str, text: str) -> list[IgnoredTest]:
    lines = text.splitlines()
    found = []
    for index, line in enumerate(lines):
        match = IGNORE.match(line)
        if not match:
            continue
        for fn_index in range(index + 1, min(index + 20, len(lines))):
            fn = FN.search(lines[fn_index])
            if fn:
                break
        else:
            raise ValueError(f"{path}:{index + 1}: #[ignore] without a following fn")
        body = _body(lines, fn_index)
        found.append(IgnoredTest(
            package=package, path=path, line=index + 1, name=fn.group(1),
            reason=(match.group(1) or "").replace('\\"', '"'),
            env=tuple(sorted(set(ENV.findall(body)))),
            calls_shader_worker=bool(SHADER_WORKER_HELPER.search(body))))
    return found


def classify(test: IgnoredTest) -> str:
    """The group of a test; the first matching rule wins."""
    reason = test.reason
    env = set(test.env) | set(REASON_ENV.findall(reason))
    if re.search(r'helper of|subprocess helper|in a child process', reason):
        return "helper"
    if "WLR_MANAGER_SCOPE_FIXTURE" in env:
        return "kernel-scope"
    if re.search(r'_probe\.py', reason):
        return "probe"
    if re.search(r'measurement|benchmark|timing|prints|uevent', reason, re.I):
        return "measurement"
    local_env = any(LOCAL_ENV.search(v) for v in env)
    # After the child-process helpers above, "helper" is the CEF helper.
    needs_cef = (re.search(r'CEF|Chromium|browser|\bhelper\b', reason, re.I)
                 or any(v.startswith(("WLR_CEF_", "WLR_WEB_")) for v in env))
    cef_file = "cef" in Path(test.path).name
    if needs_cef or cef_file:
        if local_env:
            return "local-content"
        if re.search(r'\bsink\b', reason, re.I) or env & {"WLR_AUDIO_TEST_SINK", "WLR_WEB_ROUTE_RUNTIME"}:
            return "cef-audio"
    if needs_cef:
        return "dmabuf" if re.search(r'\bLINEAR DMA-BUF\b', reason) else "cef"
    if re.search(r'X server|Wayland', reason):
        return "desktop"
    if APPOINTMENT.search(reason):
        return "appointment"
    if LOCAL.search(reason) or local_env:
        return "local-content"
    if env - PROVIDED_ENV:
        return "appointment"
    # "Pulse" capitalised is the sound server; a lowercase pulse is the scene effect.
    if (re.search(r'(?i:\bsink\b|monitor)|\bPulse\b', reason)
            or any(v.startswith("WLR_AUDIO_") or v.endswith("_SINK") for v in env)):
        return "audio"
    if env & {"WLR_SCRIPT_WORKER_BIN", "WLR_APP_SCRIPT_WORKER"}:
        return "script-worker"
    if "WLR_SHADER_WORKER" in env or test.calls_shader_worker:
        return "gpu-shader-worker"
    # "ENV only" with no variable named: a helper reads inputs the gate does not have.
    if re.match(r'ENV', reason):
        return "appointment"
    if re.search(r'\blibplacebo\b', reason, re.I):
        return "libplacebo"
    if re.search(r'\bFFmpeg\b.*\blibx264\b.*\bVA-API H\.264 decode\b', reason, re.I):
        return "vaapi"
    # Keep VA-API DMA-BUF import in the GPU group.
    if re.search(r'\b(ffmpeg|ffprobe)\b', reason, re.I) and not re.search(r'VA-?API', reason, re.I):
        return "ffmpeg"
    if re.search(r'Vulkan|GPU|image gate', reason, re.I):
        return "gpu"
    if cef_file:
        return "cef"
    return "unclassified"


def scan(root: Path = ROOT) -> list[IgnoredTest]:
    tests = []
    for path in sorted((root / "crates").rglob("*.rs")):
        rel = path.relative_to(root)
        if "target" in rel.parts:
            continue
        for test in scan_source(rel.parts[1], str(rel), path.read_text(encoding="utf-8")):
            test.group = classify(test)
            tests.append(test)
    return tests


def problems(tests: list[IgnoredTest]) -> list[str]:
    out = [f"{t.path}:{t.line} {t.name}: unclassified ({t.reason!r})"
           for t in tests if t.group == "unclassified"]
    seen: dict[tuple[str, str], str] = {}
    for t in tests:
        key = (t.package, t.name)
        if key in seen and seen[key] != t.group and GROUPS[t.group].runnable:
            out.append(f"{t.package}::{t.name}: in groups {seen[key]} and {t.group}; "
                       "a name filter cannot tell them apart")
        seen.setdefault(key, t.group)
    return out


def nextest_filter(tests: list[IgnoredTest]) -> str:
    by_package: dict[str, list[str]] = {}
    for t in tests:
        by_package.setdefault(t.package, []).append(t.name)
    parts = [f"(package({pkg}) & test(/(^|::)({'|'.join(sorted(set(names)))})$/))"
             for pkg, names in sorted(by_package.items())]
    return " | ".join(parts)


def target_dir(root: Path = ROOT) -> Path:
    value = os.environ.get("CARGO_TARGET_DIR")
    return Path(value) if value else root / "target"


def cef_runtime(explicit: str | None, environ=None) -> Path:
    if explicit is None:
        try:
            data_home = pkg.gui_locations(environ=environ)["data_home"]
            explicit = pkg.existing_cef_runtime(data_home + "/" + pkg.INSTALL_FILE)
        except pkg.PackageError as error:
            raise SystemExit("no CEF135 runtime: pass --cef-runtime DIR") from error
    if explicit:
        runtime = Path(explicit).absolute()
        if (runtime / "libcef.so").is_file():
            return runtime
    raise SystemExit("no CEF135 runtime: pass --cef-runtime DIR")


def heavy(command: list[str], exclusive: bool = True) -> list[str]:
    """The gate holds all three slots; `verify` (a listing) takes one, with cargo -j 4."""
    if exclusive:
        return [str(ROOT / "tools" / "heavy.sh"), "--exclusive", "--", *command]
    jobs = [("4" if i and command[i - 1] in ("-j", "--build-jobs") else c)
            for i, c in enumerate(command)]
    return [str(ROOT / "tools" / "heavy.sh"), "--", *jobs]


def nextest_command(tests: list[IgnoredTest], action: str, serial: bool = False) -> list[str]:
    # In nextest `-j` is --test-threads; cargo's build jobs are --build-jobs.
    cmd = ["cargo", "nextest", action, "--workspace", "--build-jobs", "6", "--features", FEATURES,
           "--run-ignored", "only"]
    if action == "run":
        cmd += ["--no-fail-fast", "--test-threads", "1" if serial else "6"]
    elif action == "list":
        cmd += ["--message-format", "json"]
    return [*cmd, "-E", nextest_filter(tests)]


def worker_env(target: Path) -> dict[str, str]:
    script = str(target / "debug" / "wlr-script-worker")
    return {"WLR_SHADER_WORKER": str(target / "debug" / "wlr-shader-worker"),
            "WLR_SCRIPT_WORKER_BIN": script, "WLR_APP_SCRIPT_WORKER": script,
            "WLR_CEF_HELPER": str(target / "debug" / "wlr-cef-helper"),
            "WLR_VIDEO_HWDEC_BIN": str(target / "debug" / "wlr-video-hwdec")}


def build_workers_command() -> list[str]:
    return ["cargo", "build", "-j", "6", "-p", "wlr-shader-worker", "--bin", "wlr-shader-worker",
            "-p", "wlr-script", "--bin", "wlr-script-worker",
            "-p", "wlr-web", "--bin", "wlr-cef-helper",
            "-p", "wlr-video-hwdec", "--bin", "wlr-video-hwdec"]


def transient_unit(
    unit: str, max_seconds: int, command: list[str], *, wait: bool,
    properties: tuple[str, ...] = (), env: dict[str, str] | None = None,
) -> list[str]:
    cmd = ["systemd-run", "--user"]
    if wait:
        cmd += ["--wait", "--pipe"]
    cmd += ["--collect"]
    for prop in (*properties, f"RuntimeMaxSec={max_seconds}"):
        cmd += ["-p", prop]
    for key, value in (env or {}).items():
        cmd += ["-E", f"{key}={value}"]
    return [*cmd, f"--unit={unit}", *command]


def unit_command(binary: str, full_name: str, pid: int) -> list[str]:
    return transient_unit(
        f"wlr-owned-scope-test-{pid}", UNIT_MAX_SECONDS,
        [binary, "--exact", full_name, "--ignored", "--test-threads=1"],
        wait=True, properties=("Delegate=yes", "DelegateSubgroup=manager"),
        env={"WLR_MANAGER_SCOPE_FIXTURE": "1"})


def audio_unit_name(pid: int) -> str:
    return f"wlr-audio-test-{pid}"


def audio_sink_name(pid: int) -> str:
    return f"wlr_audio_test_{pid}"


def audio_config() -> dict[str, str]:
    no_dbus = "context.properties = { support.dbus = false }\n"
    return {
        "wireplumber/wireplumber.conf.d/90-wlr-audio-test.conf": """\
wireplumber.profiles = {
  main = {
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
    support.dbus = disabled
    support.reserve-device = disabled
    support.logind = disabled
    support.portal-permissionstore = disabled
  }
}
""",
        "pipewire/pipewire.conf.d/90-wlr-audio-test.conf": no_dbus,
        "pipewire/pipewire-pulse.conf.d/90-wlr-audio-test.conf":
            no_dbus + "pulse.properties = { pulse.cmd.always-sink = false }\n",
    }


def audio_unit_command(root: Path, pid: int) -> list[str]:
    # The packaged units have startup ordering and socket activation. This unit owns its socket.
    start = ('pipewire &\n'
             'while [ ! -S "$PIPEWIRE_RUNTIME_DIR/pipewire-0" ]; do sleep 0.05; done\n'
             'wireplumber &\n'
             'pipewire-pulse &\n'
             'wait')
    return transient_unit(
        audio_unit_name(pid), AUDIO_UNIT_MAX_SECONDS,
        ["sh", "-c", start],
        wait=False,
        properties=("UnsetEnvironment=DBUS_SESSION_BUS_ADDRESS PULSE_SERVER PULSE_RUNTIME_PATH "
                    "PIPEWIRE_REMOTE PIPEWIRE_CORE PIPEWIRE_CONFIG_DIR PIPEWIRE_CONFIG_PREFIX "
                    "PIPEWIRE_CONFIG_NAME WIREPLUMBER_CONFIG_DIR DISPLAY WAYLAND_DISPLAY",),
        env={"XDG_RUNTIME_DIR": str(root), "PIPEWIRE_RUNTIME_DIR": str(root),
             "XDG_CONFIG_HOME": str(root / "config"), "XDG_STATE_HOME": str(root / "state")})


def audio_test_env(root: Path, pid: int) -> dict[str, str]:
    return {"PULSE_SERVER": f"unix:{root / 'pulse' / 'native'}",
            "WLR_AUDIO_TEST_SINK": audio_sink_name(pid),
            "XDG_RUNTIME_DIR": str(root), "PIPEWIRE_RUNTIME_DIR": str(root)}


def audio_socket_in_runtime(root: Path, server: str) -> bool:
    if not server.startswith("unix:"):
        return False
    try:
        socket = Path(server.removeprefix("unix:")).resolve()
        return socket == root.resolve() / "pulse" / "native"
    except (OSError, RuntimeError):
        return False


def isolation_problems(root: Path, server: str, sink: str, sinks: str, sources: str) -> list[str]:
    issues = []
    if not audio_socket_in_runtime(root, server):
        issues.append(f"socket outside the gate directory: {server}")
    for kind, listing, expected in (("sink", sinks, sink),
                                    ("source", sources, f"{sink}.monitor")):
        names = {line.partition("\t")[2].partition("\t")[0] for line in listing.splitlines()}
        if names != {expected}:
            issues.append(f"unexpected {kind}(s) {sorted(names)!r}; expected only {expected!r}")
    return issues


@contextlib.contextmanager
def audio_server(run, dry_run: bool, pid: int, socket_timeout: float = 10.0):
    root = (Path(tempfile.gettempdir()) / "wlr-audio-test-XXXXXX" if dry_run
            else Path(tempfile.mkdtemp(prefix="wlr-audio-test-")).absolute())
    env = audio_test_env(root, pid)
    server, sink = env["PULSE_SERVER"], env["WLR_AUDIO_TEST_SINK"]
    refusal = "ignored_gate: audio: refusing to run: "
    try:
        if not dry_run:
            for path, config in audio_config().items():
                dst = root / "config" / path
                dst.parent.mkdir(parents=True, exist_ok=True)
                dst.write_text(config, encoding="utf-8")
            (root / "state").mkdir()
        try:
            run(audio_unit_command(root, pid))
            if not dry_run:
                socket = root / "pulse" / "native"
                deadline = time.monotonic() + socket_timeout
                while not socket.exists():
                    if time.monotonic() >= deadline:
                        raise SystemExit(f"{refusal}timed out waiting for {socket}")
                    time.sleep(0.05)
                # Check before the first pactl command, which changes the server.
                if not audio_socket_in_runtime(root, server):
                    raise SystemExit(f"{refusal}socket outside the gate directory: {server}")
            pulse = ["pactl", "--server", server]
            run([*pulse, "load-module", "module-null-sink", f"sink_name={sink}",
                 "format=float32le", "rate=48000", "channels=2"], capture=True)
            sinks = run([*pulse, "list", "short", "sinks"], capture=True)
            sources = run([*pulse, "list", "short", "sources"], capture=True)
            if not dry_run:
                issues = isolation_problems(root, server, sink, sinks, sources)
                if issues:
                    raise SystemExit(refusal + "; ".join(issues))
            yield env
        finally:
            run(["systemctl", "--user", "stop", audio_unit_name(pid)], check=False)
    finally:
        if not dry_run:
            shutil.rmtree(root, ignore_errors=True)


def listed_matches(listing: dict) -> set[tuple[str, str]]:
    """(package, full test name) of every test the filter matched in `nextest list` JSON."""
    out = set()
    for suite in listing.get("rust-suites", {}).values():
        package = suite.get("package-name") or suite.get("binary-id", "").split("::")[0]
        for name, case in suite.get("testcases", {}).items():
            if case.get("filter-match", {}).get("status") == "matches":
                out.add((package, name))
    return out


def missing_from_listing(tests: list[IgnoredTest], listed: set[tuple[str, str]]) -> list[str]:
    missing = []
    for t in tests:
        if not any(pkg == t.package and (name == t.name or name.endswith("::" + t.name))
                   for pkg, name in listed):
            missing.append(f"{t.package}::{t.name} ({t.path}:{t.line})")
    return missing


def bin_test_binary(package: str, run, exclusive: bool = True) -> str:
    """Path of the binary target's unit-test harness, built with the gate's features."""
    out = run(heavy(["cargo", "test", "-j", "6", "-p", package, "--features", "bench",
                     "--bins", "--no-run", "--message-format", "json"], exclusive), capture=True)
    binaries = []
    for line in out.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        target = message.get("target", {})
        if (message.get("reason") == "compiler-artifact" and message.get("executable")
                and "bin" in target.get("kind", []) and message.get("profile", {}).get("test")):
            binaries.append(message["executable"])
    if len(binaries) != 1:
        raise SystemExit(f"ignored_gate: expected one bin test binary for {package}, got {binaries}")
    return binaries[0]


def full_test_name(binary: str, name: str, run) -> str:
    out = run([binary, "--list", "--ignored", "--format", "terse"], capture=True)
    names = [line.rsplit(": ", 1)[0] for line in out.splitlines() if line.endswith(": test")]
    matches = [n for n in names if n == name or n.endswith("::" + name)]
    if len(matches) != 1:
        raise SystemExit(f"ignored_gate: {name}: expected one test in {binary}, got {matches}")
    return matches[0]


def _runner(dry_run: bool, extra_env: dict[str, str]):
    def run(cmd: list[str], capture: bool = False, check: bool = True) -> str:
        print("+ " + " ".join([*(f"{k}={shlex.quote(v)}" for k, v in extra_env.items()),
                               shlex.join(cmd)]), flush=True)
        if dry_run:
            return ""
        env = {**os.environ, **extra_env}
        env.setdefault("HEAVY_TIMEOUT", DEFAULT_HEAVY_TIMEOUT)
        result = subprocess.run(cmd, cwd=ROOT, env=env, text=True,
                                stdout=subprocess.PIPE if capture else None)
        if check and result.returncode != 0:
            raise subprocess.CalledProcessError(result.returncode, cmd)
        return result.stdout or ""
    return run


def cmd_inventory(args) -> int:
    tests = scan()
    if args.json:
        json.dump([dataclasses.asdict(t) for t in tests], sys.stdout, indent=1)
        print()
    else:
        print(f"ignored tests: {len(tests)}")
        for name, group in GROUPS.items():
            members = [t for t in tests if t.group == name]
            if not members:
                continue
            state = "RUN " if group.runnable else "skip"
            print(f"  {state} {name:18} {len(members):4}  {group.why}")
            if args.verbose:
                for t in members:
                    print(f"         {t.path}:{t.line} {t.name}")
    issues = problems(tests)
    for issue in issues:
        print(f"ignored_gate: {issue}", file=sys.stderr)
    return 1 if issues else 0


def _selected(tests: list[IgnoredTest], groups: list[str]) -> dict[str, list[IgnoredTest]]:
    return {g: [t for t in tests if t.group == g] for g in groups
            if any(t.group == g for t in tests)}


def _check(tests: list[IgnoredTest]) -> None:
    issues = problems(tests)
    if issues:
        raise SystemExit("ignored_gate: " + "\nignored_gate: ".join(issues))


def cmd_verify(args) -> int:
    tests = scan()
    _check(tests)
    run = _runner(False, {})
    selected = _selected(tests, [g for g in GROUPS if GROUPS[g].runnable])
    nextest = [t for g, ts in selected.items() if g != "kernel-scope" for t in ts]
    listing = run(heavy(nextest_command(nextest, "list"), exclusive=False), capture=True)
    missing = missing_from_listing(nextest, listed_matches(json.loads(listing)))
    for t in selected.get("kernel-scope", []):
        binary = bin_test_binary(t.package, run, exclusive=False)
        print(f"kernel-scope: {full_test_name(binary, t.name, run)}")
    for line in missing:
        print(f"ignored_gate: not found by the filter: {line}", file=sys.stderr)
    found = len(nextest) - len(missing)
    print(f"verify: {found}/{len(nextest)} nextest tests found; "
          f"{len(selected.get('kernel-scope', []))} kernel-scope tests resolved")
    return 1 if missing else 0


def cmd_run(args) -> int:
    tests = scan()
    _check(tests)
    groups = args.group or [g for g in GROUPS if GROUPS[g].runnable]
    for g in groups:
        if g not in GROUPS or not GROUPS[g].runnable:
            raise SystemExit(f"ignored_gate: {g} is not a runnable group")
    selected = _selected(tests, groups)
    target = target_dir()
    workers = worker_env(target)
    results: dict[str, str] = {}
    if "cef" in selected:
        try:
            workers["WLR_CEF_RUNTIME"] = str(cef_runtime(args.cef_runtime))
        except SystemExit as error:
            results["cef"] = f"REFUSED: {error}"
    if {"gpu-shader-worker", "script-worker", "cef", "vaapi"} & (selected.keys() - results.keys()):
        _runner(args.dry_run, {})(heavy(build_workers_command()))
    for group, members in selected.items():
        if group in results:
            continue
        env = {k: v for k, v in workers.items() if k in GROUPS[group].env}
        run = _runner(args.dry_run, env)
        try:
            if group == "kernel-scope":
                for t in members:
                    if args.dry_run:
                        binary, full = f"<{t.package} bin test binary>", f"<...>::{t.name}"
                    else:
                        binary = bin_test_binary(t.package, run)
                        full = full_test_name(binary, t.name, run)
                    run(heavy(unit_command(binary, full, os.getpid())))
            elif group == "audio":
                try:
                    with audio_server(_runner(args.dry_run, {}), args.dry_run, os.getpid()) as env:
                        _runner(args.dry_run, env)(heavy(nextest_command(members, "run", serial=True)))
                except SystemExit as error:
                    results[group] = f"REFUSED: {error}"
                    continue
            else:
                run(heavy(nextest_command(members, "run", serial=group in {"script-worker", "cef"})))
            results[group] = "dry-run" if args.dry_run else "ok"
        except subprocess.CalledProcessError as error:
            results[group] = f"FAILED (exit {error.returncode})"
    print("\nignored-tests gate:")
    for group, members in selected.items():
        print(f"  {group:18} {len(members):4}  {results.get(group, 'not run')}")
    skipped = [t for t in tests if not GROUPS[t.group].runnable]
    print(f"  not run on this host: {len(skipped)} (`inventory -v` lists them with reasons)")
    return 0 if all(r in ("ok", "dry-run") for r in results.values()) else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    inventory = sub.add_parser("inventory")
    inventory.add_argument("-v", "--verbose", action="store_true")
    inventory.add_argument("--json", action="store_true")
    inventory.set_defaults(func=cmd_inventory)
    sub.add_parser("verify").set_defaults(func=cmd_verify)
    run = sub.add_parser("run")
    run.add_argument("--group", action="append", choices=[g for g in GROUPS if GROUPS[g].runnable])
    run.add_argument("--cef-runtime", metavar="DIR")
    run.add_argument("--dry-run", action="store_true")
    run.set_defaults(func=cmd_run)
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
