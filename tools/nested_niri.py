"""A trial's own nested niri: its supervision, the identity of its processes and their cleanup.

`Probe` starts niri with a private runtime directory as a window of the display it is given,
remembers every process and systemd scope below its own children and refuses to go on when one it
pinned is gone. A trial subclasses it. The protected state is a denylist of wallpaper processes that
must stay as they are, never an authority to signal anything.
"""
import hashlib
import json
import os
from pathlib import Path
import select
import stat
import subprocess
import time

import audio_daily_probe as safe
import desktop_trial as trial

MAX_JSON = 1 << 20
RUN_SECONDS = 125


def read_json(path):
    with path.open("rb") as stream:
        data = stream.read(MAX_JSON + 1)
    if len(data) > MAX_JSON:
        raise ValueError("probe JSON exceeds limit")
    return json.loads(data)


def absolute(value):
    path = Path(value)
    if not path.is_absolute():
        raise ValueError("probe paths must be absolute")
    return path.resolve(strict=True)


def protected_snapshot(path):
    """Read saved state; it is only a denylist and never signal authority."""
    state = read_json(path)
    saved = state.get("rust_processes", [])
    if state.get("phase") != "running" or len(saved) != 2:
        raise ValueError("expected the two protected running wallpaper roots")
    result = {}
    for record in saved:
        current = trial.snapshot(record["pid"])
        if not trial.same_process(record, current):
            raise RuntimeError("protected wallpaper identity changed")
        executable = trial.file_identity(Path("/proc") / str(record["pid"]) / "exe")
        digest = hashlib.sha256(json.dumps(current, sort_keys=True).encode()).hexdigest()
        result[str(record["pid"])] = {**safe.identity(record["pid"]),
                                   "snapshot_sha256": digest, "executable_identity": executable}
    return result


def live(record, fd):
    return not select.select([fd], [], [], 0)[0] and safe.identity(record["pid"]) == record


def main_cef_arguments(arguments):
    if not arguments or any(arg in ("--caps-bootstrap", "--abi-check") or arg.startswith("--type=") for arg in arguments):
        return False
    return all(sum(arg.startswith(prefix) for arg in arguments) == 1
               for prefix in ("--wlr-width=", "--wlr-height=", "--wlr-scale120=", "--wlr-epoch="))


class Interrupts:
    """Handlers only record. Ordinary checkpoints cancel after resources are owned."""
    def __init__(self):
        self.received, self.result = [], None

    def attach(self, result):
        self.result = result
        result["interrupts"] = self.received
        if self.received:
            result["status"] = "FAIL"

    def handle(self, number, _frame):
        self.received.append(number)
        if self.result is not None:
            self.result["status"] = "FAIL"

    def checkpoint(self):
        if self.received:
            raise InterruptedError("trial interrupted; cleaning owned resources")


class Probe:
    def __init__(self, args, data, pipe, interrupts):
        self.args, self.data, self.pipe = args, data, pipe
        self.interrupts = interrupts
        self.children, self.tracked, self.scopes = [], {}, {}
        self.deadline = time.monotonic() + RUN_SECONDS
        self.env = dict(os.environ)
        self.result = {"status": "FAIL", "events": [], "screenshots": [],
                       "driver_sha256": safe.fingerprint(Path(__file__)),
                       "shared_helper_sha256": safe.fingerprint(Path(safe.__file__)),
                       "engine_sha256": data["engine"]["sha256"],
                       "helper_sha256": data["helper"]["sha256"]}
        interrupts.attach(self.result)

    def tick(self):
        self.interrupts.checkpoint()
        if time.monotonic() >= self.deadline:
            raise TimeoutError("trial deadline of 125 s")
        if select.select([self.pipe], [], [], 0)[0] and not os.read(self.pipe, 1):
            raise InterruptedError("probe supervisor disappeared")
        safe.remember_descendants(self.children, self.tracked)
        safe.remember_scopes(self.tracked, self.scopes, self.env)

    def event(self, kind, **value):
        self.result["events"].append({"monotonic": time.monotonic(), "event": kind, **value})

    def observed_helpers(self, worker):
        descendants = safe.descendants([worker["pid"]])
        helpers = []
        for fd, item in self.tracked.values():
            if (item["pid"] not in descendants or select.select([fd], [], [], 0)[0]
                    or Path(item["exe"]).name not in (self.data["helper"]["path"].name, "wlr-cef-helper")):
                continue
            arguments = [value.decode() for value in trial.bounded_read(Path("/proc") / str(item["pid"]) / "cmdline").split(b"\0") if value]
            if not main_cef_arguments(arguments):
                continue
            if safe.fingerprint(Path("/proc") / str(item["pid"]) / "exe") != self.data["helper"]["sha256"]:
                raise RuntimeError("observed helper ELF mismatch")
            maps = trial.bounded_read(Path("/proc") / str(item["pid"]) / "maps")
            if not any(b"r-xp" in line and b"/runtime/libcef.so" in line for line in maps.splitlines()):
                continue
            matches = [(name, scope) for name, scope in self.scopes.items()
                       if item["pid"] in safe.cgroup_pids(scope["ControlGroup"])]
            if len(matches) != 1:
                continue
            name, scope = matches[0]
            current_scope = safe.scope_info(name, self.env)
            if current_scope.get("InvocationID") != scope["InvocationID"]:
                raise RuntimeError("candidate helper resource scope identity changed")
            if not live(item, fd):
                raise RuntimeError("observed helper identity changed across ELF read")
            helpers.append({**item, "argv": arguments, "scope": {"unit": name, **current_scope},
                            "libcef_maps_sha256": hashlib.sha256(maps).hexdigest()})
        return helpers

    def start_nested(self, runtime):
        config = runtime / "config.kdl"; config.write_text(safe.CONFIG)
        host_runtime = os.environ["XDG_RUNTIME_DIR"]
        parent = Path(os.environ["WAYLAND_DISPLAY"])
        if not parent.is_absolute():
            parent = Path(host_runtime) / parent
        if not stat.S_ISSOCK(parent.stat().st_mode):
            raise RuntimeError("parent Wayland endpoint is not a socket")
        nested = dict(os.environ, XDG_RUNTIME_DIR=str(runtime), WAYLAND_DISPLAY=str(parent),
                      XDG_CONFIG_HOME=str(runtime), XDG_CACHE_HOME=str(runtime / "cache"),
                      XDG_DATA_HOME=str(runtime / "data"), WINIT_UNIX_BACKEND="wayland")
        for key in ("NIRI_SOCKET", "DISPLAY", "WAYLAND_SOCKET", "NIRI_CONFIG"):
            nested.pop(key, None)
        check = subprocess.run(["niri", "validate", "--config", str(config)], env=nested,
                               capture_output=True, timeout=5)
        (self.args.output / "config-validation.log").write_bytes(check.stdout + check.stderr)
        check.check_returncode()
        with (self.args.output / "niri.log").open("wb") as log:
            niri = subprocess.Popen(["niri", "--config", str(config)], env=nested, stdout=log, stderr=subprocess.STDOUT)
        self.children.append(niri); safe.registry_update(children=self.children)
        self.niri_record = safe.identity(niri.pid)
        until = time.monotonic() + 15
        while time.monotonic() < until:
            self.tick()
            if niri.poll() is not None:
                raise RuntimeError("nested compositor ended before readiness")
            ns, ws = safe.sockets(runtime, "niri*.sock"), safe.sockets(runtime, "wayland-*")
            if len(ns) == len(ws) == 1:
                nested.update(NIRI_SOCKET=str(ns[0]), WAYLAND_DISPLAY=str(ws[0]))
                if not safe.owned_socket_peer(ns[0], self.niri_record):
                    raise RuntimeError("nested IPC peer mismatch")
                outputs = safe.ipc(nested, "outputs")
                active = [name for name, value in outputs.items() if value.get("current_mode") is not None]
                if len(active) == 1:
                    if time.monotonic() >= until:
                        break
                    self.output, self.nested = active[0], nested
                    self.env = safe.single_engine_environment(nested, host_runtime)
                    self.result.update(niri=self.niri_record, nested_outputs=outputs)
                    return
            time.sleep(.1)
        raise TimeoutError("owned nested compositor15s readiness deadline")
