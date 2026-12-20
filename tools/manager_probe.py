#!/usr/bin/python3
"""Finite silent RUN-01B probe in an owned nested niri; dry-run by default.

The coordinator supplies matching frozen engine/helper/source inputs. Screenshots
require independent visual review. No audio, desktop replacement or PID adoption.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time

import audio_daily_probe as safe
import desktop_trial as trial
from package_engine import wlr_control_desired, wlr_control_protocol

MAX_JSON = 1 << 20
RUN_SECONDS = 125
ACTIVE = "active-submitted-not-scanout"
PROTOCOL_VERSION = wlr_control_protocol()
DESIRED_VERSION = wlr_control_desired()
REQUEST_ID = 1


def hello_frame(client):
    return {"hello": {"protocol": PROTOCOL_VERSION, "client": client}}


def require_hello(reply):
    hello = reply.get("hello")
    if (not isinstance(hello, dict) or type(hello.get("protocol")) is not int
            or hello["protocol"] != PROTOCOL_VERSION):
        raise RuntimeError(f"manager did not negotiate protocol {PROTOCOL_VERSION}: {reply}")


def request_frame(command, output=None, config=None):
    request = {"type": command}
    if output is not None:
        request["outputs"] = [output]
    if config is not None:
        request["config"] = config
    return {"id": REQUEST_ID, "request": request}


def accept_frame(reply):
    offer = reply.get("offer")
    token = offer.get("token") if isinstance(offer, dict) else None
    if (type(reply.get("id")) is not int or reply["id"] != REQUEST_ID
            or type(token) is not int or not 0 <= token < (1 << 64)):
        raise RuntimeError(f"invalid manager offer: {reply}")
    return {"id": REQUEST_ID, "accept": token}


def status_diagnostics(reply, command):
    if type(reply.get("id")) is not int or reply["id"] != REQUEST_ID:
        raise RuntimeError(f"wrong manager request id: {reply}")
    result = reply.get("result")
    expected = "status" if command == "status" else "accepted"
    if not isinstance(result, dict) or result.get("type") != expected:
        raise RuntimeError(f"unexpected manager {command} response: {reply}")
    status = result if expected == "status" else result.get("status")
    diagnostics = status.get("diagnostics") if isinstance(status, dict) else None
    # These probes inspect process, retirement and audio evidence in the
    # manager's diagnostic snapshot.
    if not isinstance(diagnostics, dict):
        raise RuntimeError(f"manager {command} response lacks status diagnostics")
    return diagnostics


def read_json(path):
    with path.open("rb") as stream:
        data = stream.read(MAX_JSON + 1)
    if len(data) > MAX_JSON:
        raise ValueError("probe JSON exceeds limit")
    return json.loads(data)


def inputs(path):
    value = read_json(path)
    keys = {"version", "engine", "helper", "runtime", "assets", "scene_project",
            "video_project", "web_project", "protected_state"}
    if set(value) != keys or value["version"] != 1:
        raise ValueError("invalid probe input schema")
    for role in ("engine", "helper"):
        binary = value[role]
        if set(binary) != {"path", "sha256"} or not re.fullmatch("[0-9a-f]{64}", binary["sha256"]):
            raise ValueError("binary needs exact path and SHA-256")
        binary["path"] = absolute(binary["path"])
        if safe.fingerprint(binary["path"]) != binary["sha256"]:
            raise ValueError(f"{role} binary hash mismatch")
    for key in keys - {"version", "engine", "helper"}:
        value[key] = absolute(value[key])
    for kind in ("scene", "video", "web"):
        if read_json(value[kind + "_project"] / "project.json").get("type") != kind:
            raise ValueError(f"probe needs a real {kind} project, not a thumbnail/preset")
    return value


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


def output_row(status, name):
    if (status.get("ok") is not True or status.get("durability_unknown") is not False
            or status.get("unconfirmed_previous_owner") is not False or status.get("last_error")
            or status.get("quarantine")):
        raise RuntimeError("manager status reports an error, unknown durability or quarantine")
    matches = [row for row in status["outputs"] if row["output"] == name]
    if len(matches) != 1:
        raise RuntimeError("expected exactly one selected output")
    row = matches[0]
    if row.get("recovery") or row.get("last_failure"):
        raise RuntimeError("selected output has an unconfirmed failure")
    return row


def require_active(row, project):
    if (row["stage"] != ACTIVE or (row.get("confirmed") or {}).get("project") != str(project)
            or (row.get("desired") or {}).get("project") != str(project) or not row.get("worker")):
        raise RuntimeError("actual submitted/confirmed source does not match the requested project")


def require_stopped(row, confirmed):
    if row["stage"] != "stopped" or row.get("worker") is not None or row.get("enabled") is not False:
        raise RuntimeError("cancelled/stopped output regained a worker or activation")
    if row.get("confirmed") != confirmed:
        raise RuntimeError("cancelled candidate replaced the last-confirmed assignment")


def live(record, fd):
    return not select.select([fd], [], [], 0)[0] and safe.identity(record["pid"]) == record


def retirement_observation(pins, scopes):
    return {"unexited": [record for record, fd in pins if not select.select([fd], [], [], 0)[0]],
            "populated_scopes": {name: sorted(pids) for name, scope in scopes.items()
                                 if (pids := safe.cgroup_pids(scope["ControlGroup"]))}}


def require_retired(observation):
    if observation["unexited"] or observation["populated_scopes"]:
        raise RuntimeError("cancelled native worker/helper/scope has not retired")


def main_cef_arguments(arguments):
    if not arguments or any(arg in ("--caps-bootstrap", "--abi-check") or arg.startswith("--type=") for arg in arguments):
        return False
    return all(sum(arg.startswith(prefix) for arg in arguments) == 1
               for prefix in ("--wlr-width=", "--wlr-height=", "--wlr-scale120=", "--wlr-epoch="))


def require_same_candidate(row, candidate, confirmed, project, stages):
    worker = row.get("worker")
    if (row["stage"] not in stages or row.get("confirmed") != confirmed
            or (row.get("desired") or {}).get("project") != str(project) or not worker
            or any(worker.get(key) != candidate.get(key) for key in ("pid", "request", "sequence"))):
        raise RuntimeError("candidate identity/state changed or activation preceded cancellation")


def require_cancelling(row, candidate, previous, confirmed, project):
    if row.get("enabled") is not False:
        raise RuntimeError("stop response retained enabled intent")
    identities = [candidate] + ([previous] if previous else [])
    for identity in identities:
        if row.get("worker") and all(row["worker"].get(key) == identity.get(key) for key in ("pid", "request", "sequence")):
            require_same_candidate(row, identity, confirmed, project, {"retiring"})
            return
    raise RuntimeError("stop exposed an unknown worker lifetime")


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
            raise InterruptedError("manager probe interrupted; cleaning owned resources")


class Probe:
    def __init__(self, args, data, pipe, interrupts):
        self.args, self.data, self.pipe = args, data, pipe
        self.interrupts = interrupts
        self.children, self.tracked, self.scopes = [], {}, {}
        self.deadline = time.monotonic() + RUN_SECONDS
        self.env = dict(os.environ)
        self.manager = self.manager_pin = None
        self.stopping = False
        self.manager_descendants = set()
        self.worker_pins = {}
        self.result = {"status": "FAIL", "events": [], "screenshots": [],
                       "driver_sha256": safe.fingerprint(Path(__file__)),
                       "shared_helper_sha256": safe.fingerprint(Path(safe.__file__)),
                       "engine_sha256": data["engine"]["sha256"],
                       "helper_sha256": data["helper"]["sha256"]}
        interrupts.attach(self.result)

    def tick(self):
        self.interrupts.checkpoint()
        if time.monotonic() >= self.deadline:
            raise TimeoutError("manager probe aggregate125s deadline")
        if select.select([self.pipe], [], [], 0)[0] and not os.read(self.pipe, 1):
            raise InterruptedError("probe supervisor disappeared")
        if self.manager_pin and not self.stopping and not live(*self.manager_pin):
            raise RuntimeError("exact owned manager ended before the requested shutdown")
        safe.remember_descendants(self.children, self.tracked)
        safe.remember_scopes(self.tracked, self.scopes, self.env)
        if self.manager is not None:
            self.manager_descendants.update(safe.descendants([self.manager.pid]))

    def event(self, kind, **value):
        self.result["events"].append({"monotonic": time.monotonic(), "event": kind, **value})

    def request(self, command, output=None, config=None, refused=False):
        self.tick()
        record, fd = self.manager_pin
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(min(5, self.deadline - time.monotonic()))
            connection.connect(str(self.state / "manager.sock"))
            peer, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if peer != record["pid"] or uid != os.getuid() or not live(record, fd):
                raise RuntimeError("manager socket is not the exact owned controller")

            def send(value):
                remaining = self.deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("probe manager request deadline")
                connection.settimeout(min(5, remaining))
                connection.sendall(json.dumps(value).encode() + b"\n")

            frame = bytearray()

            def receive():
                until = min(self.deadline, time.monotonic() + 5)
                while b"\n" not in frame:
                    remaining = until - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("probe manager response deadline")
                    connection.settimeout(remaining)
                    chunk = connection.recv(4096)
                    if not chunk:
                        raise RuntimeError("manager disconnected before response")
                    frame.extend(chunk)
                    if len(frame) > MAX_JSON:
                        raise ValueError("manager response exceeds byte limit")
                end = frame.index(b"\n")
                value = json.loads(frame[:end])
                del frame[:end + 1]
                if not isinstance(value, dict):
                    raise RuntimeError("manager response is not an object")
                return value

            send(hello_frame("manager-probe"))
            require_hello(receive())
            send(request_frame(command, output, config))
            reply = receive()
            if "offer" in reply:
                if refused or command == "status":
                    raise RuntimeError(f"unexpected manager offer for {command}: {reply}")
                send(accept_frame(reply))
                reply = receive()
        error = reply.get("error")
        if isinstance(error, dict) and type(reply.get("id")) is int and reply["id"] == REQUEST_ID:
            if not refused:
                raise RuntimeError(f"manager refused {command}: {error}")
            status = reply
        elif refused:
            raise RuntimeError(f"expected manager to refuse {command}: {reply}")
        else:
            status = status_diagnostics(reply, command)
        self.event(command, response=reply)
        return status

    def wait(self, output, predicate, seconds=30):
        until = min(self.deadline, time.monotonic() + seconds)
        while time.monotonic() < until:
            row = output_row(self.request("status"), output)
            if predicate(row):
                if time.monotonic() >= until:
                    break
                return row
            time.sleep(.05)
        raise TimeoutError(f"manager output did not reach required state: {output}")

    def assignment(self, output, project):
        return {"output": output, "project": str(project), "assets": str(self.data["assets"]),
                "fps": 30, "audio": {"mute": True, "volume": 0},
                "web": {"timezone": "UTC"}}

    def apply(self, output, project):
        config = {"version": DESIRED_VERSION, "assignments": [self.assignment(output, project)]}
        return self.request("apply", output, config)

    def pin_worker(self, row):
        pid = row["worker"]["pid"]
        key = (pid, row["worker"]["request"])
        if key in self.worker_pins:
            pinned = self.worker_pins[key]
            if not live(*pinned):
                raise RuntimeError("previously pinned worker lifetime ended")
            return pinned
        record = safe.identity(pid)
        manager_record, manager_fd = self.manager_pin
        pinned = safe.pin_discovered(record, lambda now: now["ppid"] == manager_record["pid"]
                                     and live(manager_record, manager_fd))
        if pinned is None:
            raise RuntimeError("worker does not belong to the exact live manager")
        fd, record = pinned
        try:
            if (safe.fingerprint(Path("/proc") / str(pid) / "exe") != self.data["engine"]["sha256"]
                    or not live(record, fd)):
                raise RuntimeError("actual worker ELF/identity differs from the frozen engine")
        except BaseException:
            os.close(fd)
            raise
        self.worker_pins[key] = (record, fd)
        self.event("pinned-native-worker", identity=record, worker=row["worker"])
        return record, fd

    def capture(self, label, row):
        record, _ = self.pin_worker(row)
        if row["confirmed"]["project"] in {str(self.data["web_project"]), str(safe.ROOT / "fixtures/manager/cancel-web")}:
            self.tick()
            helpers = self.observed_helpers(record)
            if not helpers:
                raise RuntimeError("active Web source lacks an observed exact-owned matching helper")
            self.event("active-native-web-helpers", worker=record, helpers=helpers)
        if not safe.owned_socket_peer(Path(self.nested["NIRI_SOCKET"]), self.niri_record):
            raise RuntimeError("screenshot target is not the owned nested compositor")
        path = self.args.output / (label + ".png")
        audit = {"label": label, "source": row["confirmed"], "worker": row["worker"]}
        safe.screenshot_action(self.nested, path, audit)
        until = min(self.deadline, time.monotonic() + 3)
        while not path.exists() and time.monotonic() < until:
            self.tick(); time.sleep(.02)
        with path.open("rb") as stream:
            header = stream.read(24)
        if len(header) != 24 or header[:8] != b"\x89PNG\r\n\x1a\n" or header[12:16] != b"IHDR":
            raise RuntimeError("nested capture is not a PNG")
        audit.update(sha256=safe.fingerprint(path), bytes=path.stat().st_size,
                     extent=list(struct.unpack(">II", header[16:24])), visual_verdict="NOT_REVIEWED")
        after = output_row(self.request("status"), self.output)
        require_active(after, Path(row["confirmed"]["project"]))
        if any(after["worker"][key] != row["worker"][key] for key in ("pid", "request", "sequence")):
            raise RuntimeError("native source generation changed across screenshot")
        self.result["screenshots"].append(audit)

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

    def write_installation(self, script_worker=None):
        engine = self.data["engine"]["path"]
        install = Path(self.env["XDG_DATA_HOME"]) / "wallarium" / "install.json"
        install.parent.mkdir(parents=True, exist_ok=True)
        install.write_text(json.dumps({
            "version": 2, "service_unit": None, "engine": str(engine),
            "workers": {
                "shader": str(engine.with_name("wlr-shader-worker")),
                "script": str(script_worker or engine.with_name("wlr-script-worker")),
                "cef_helper": str(self.data["helper"]["path"]),
                "video_hwdec": str(engine.with_name("wlr-video-hwdec")),
            },
            "cef_runtime": str(self.data["runtime"]),
        }))

    def start_manager(self):
        self.write_installation()
        with (self.args.output / "manager.log").open("wb") as log:
            self.manager = subprocess.Popen([str(self.data["engine"]["path"]), "manager", "serve",
                                            "--state-dir", str(self.state)], env=self.env,
                                           stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        self.children.append(self.manager); safe.registry_update(children=self.children)
        record = safe.identity(self.manager.pid)
        pinned = safe.pin_discovered(record, lambda now: now["ppid"] == os.getpid())
        if pinned is None:
            raise RuntimeError("could not pin the newly spawned manager")
        self.manager_pin = (record, pinned[0])
        if safe.fingerprint(Path("/proc") / str(record["pid"]) / "exe") != self.data["engine"]["sha256"]:
            raise RuntimeError("actual manager ELF mismatch")
        until = time.monotonic() + 5
        while time.monotonic() < until:
            self.tick()
            if (self.state / "manager.sock").exists():
                self.request("status"); return
            time.sleep(.02)
        raise TimeoutError("manager5s startup deadline")

    def exercise(self):
        absent = "wlr-manager-absent-" + str(os.getpid())
        if absent in self.result["nested_outputs"]:
            raise RuntimeError("absence control unexpectedly names a real output")
        self.apply(absent, self.data["web_project"])
        row = self.wait(absent, lambda row: row["stage"] == "waiting-for-output"
                        and row["worker"]["preflight"] == "metadata and web config validated")
        self.pin_worker(row)
        if row["confirmed"] is not None or any(row["worker"][key] != "not-started" for key in ("source", "renderer")):
            raise RuntimeError("absent output was prepared/confirmed")
        until = time.monotonic() + .25
        while time.monotonic() < until:
            self.tick()
            if safe.descendants([row["worker"]["pid"]]):
                raise RuntimeError("absent-output Web worker started a source helper")
            current = output_row(self.request("status"), absent)
            if current["stage"] != "waiting-for-output" or current["confirmed"] is not None:
                raise RuntimeError("absent output unexpectedly prepared/confirmed")
            time.sleep(.05)
        self.request("stop", absent)
        self.wait(absent, lambda row: row["stage"] == "stopped", 10)
        for kind in ("scene", "video", "web"):
            project = self.data[kind + "_project"]
            previous = output_row(self.request("status"), self.output) if kind != "scene" else None
            self.apply(self.output, project)
            row = self.wait(self.output, lambda row: row["stage"] == ACTIVE and row.get("confirmed", {}).get("project") == str(project))
            require_active(row, project); self.capture(kind, row)
            if previous:
                _, old_fd = self.worker_pins[(previous["worker"]["pid"], previous["worker"]["request"])]
                if not select.select([old_fd], [], [], 0)[0]:
                    raise RuntimeError("new confirmed source preceded actual old worker exit")
        before = self.request("status")
        poison = safe.ROOT / "fixtures/application/poison-package"
        config = {"version": DESIRED_VERSION, "assignments": [self.assignment(self.output, poison)]}
        self.request("apply", self.output, config, refused=True)
        if self.request("status") != before:
            raise RuntimeError("invalid application request changed accepted native state")
        self.cancel_native_candidate()
        self.request("start", self.output)
        row = self.wait(self.output, lambda row: row["stage"] == ACTIVE)
        # start resumes desired intent, which is the deliberately cancelled project.
        cancel_project = safe.ROOT / "fixtures/manager/cancel-web"
        require_active(row, cancel_project); self.capture("explicit-restart", row)
        self.request("stop", self.output)
        confirmed = row["confirmed"]
        row = self.wait(self.output, lambda row: row["stage"] == "stopped", 10)
        require_stopped(row, confirmed)

    def cancel_native_candidate(self):
        previous = output_row(self.request("status"), self.output)
        confirmed = previous["confirmed"]
        project = safe.ROOT / "fixtures/manager/cancel-web"
        accepted = output_row(self.apply(self.output, project), self.output)
        candidate = dict(accepted["worker"])
        require_same_candidate(accepted, candidate, confirmed, project, {"waiting-for-output", "preparing"})
        until = min(self.deadline, time.monotonic() + 8)
        while time.monotonic() < until:
            row = output_row(self.request("status"), self.output)
            if row["worker"] and row["stage"] in ("waiting-for-output", "preparing"):
                # Configure may advance while the native source is first built;
                # retain its observed sequence, never a different request/PID.
                if any(row["worker"][key] != candidate[key] for key in ("pid", "request")):
                    raise RuntimeError("accepted cancellation request changed owners")
                if row["worker"]["sequence"] < candidate["sequence"]:
                    raise RuntimeError("candidate geometry sequence went backwards")
                candidate["sequence"] = row["worker"]["sequence"]
            require_same_candidate(row, candidate, confirmed, project, {"waiting-for-output", "preparing"})
            if row["stage"] == "waiting-for-output":
                time.sleep(.01); continue
            if row["stage"] != "preparing" or row["confirmed"] != confirmed:
                raise RuntimeError("native cancellation missed the unactivated candidate window")
            record, worker_fd = self.pin_worker(row); self.tick()
            helpers = self.observed_helpers(record)
            if helpers:
                checked = output_row(self.request("status"), self.output)
                require_same_candidate(checked, candidate, confirmed, project, {"preparing"})
                if checked.get("enabled") is not True:
                    raise RuntimeError("candidate was cancelled before this probe's stop")
                if not live(record, worker_fd):
                    raise RuntimeError("candidate ended before cancellation acceptance")
                self.event("native-pending-cancel", worker=record, helpers=helpers)
                native_pins = [(record, worker_fd)] + [(item, self.tracked[item["pid"]][0]) for item in helpers]
                break
            time.sleep(.01)
        else:
            raise TimeoutError("native helper/preparing cancellation window not observed")
        retirement_deadline = min(self.deadline, time.monotonic() + 10)
        stopped = output_row(self.request("stop", self.output), self.output)
        while True:
            if stopped["stage"] == "stopped":
                require_stopped(stopped, confirmed); break
            # After the candidate exits, status may expose the old owned surface
            # while it is also retiring. Neither lifetime may become active again.
            require_cancelling(stopped, candidate, previous["worker"], confirmed, project)
            if time.monotonic() >= retirement_deadline:
                raise TimeoutError("native cancellation did not reach stopped within10s")
            time.sleep(.02)
            stopped = output_row(self.request("status"), self.output)
        while time.monotonic() < retirement_deadline:
            self.tick()
            require_stopped(output_row(self.request("status"), self.output), confirmed)
            observed = retirement_observation(native_pins, self.scopes)
            if not observed["unexited"] and not observed["populated_scopes"]:
                break
            time.sleep(.02)
        observed = retirement_observation(native_pins, self.scopes)
        require_retired(observed)
        require_stopped(output_row(self.request("status"), self.output), confirmed)
        if time.monotonic() >= retirement_deadline:
            raise TimeoutError("cancelled native scope exceeded10s retirement deadline")
        self.event("cancelled-native-scope-exited-before-late-window", worker=record,
                   helpers=helpers, retirement=observed)
        until = time.monotonic() + 2.2
        while time.monotonic() < until:
            require_stopped(output_row(self.request("status"), self.output), confirmed)
            time.sleep(.05)
        self.event("late-cancel-stayed-stopped", confirmed=confirmed)

    def run(self):
        started = time.monotonic()
        runtime = Path(tempfile.mkdtemp(prefix="wlr-manager-", dir="/tmp")); runtime.chmod(0o700)
        self.state = runtime / "state"
        try:
            self.result["protected_before"] = protected_snapshot(self.data["protected_state"])
            roots = [int(pid) for pid in self.result["protected_before"]]
            safe.PROTECTED = tuple(set(roots) | set(safe.descendants(roots)))
            self.start_nested(runtime); self.start_manager(); self.exercise()
            record, fd = self.manager_pin
            if not live(record, fd):
                raise RuntimeError("controller identity changed before final TERM")
            signal.pidfd_send_signal(fd, signal.SIGTERM)
            self.stopping = True
            until = min(self.deadline, time.monotonic() + 10)
            while self.manager.poll() is None and time.monotonic() < until:
                self.tick(); time.sleep(.02)
            if self.manager.poll() != 0:
                raise RuntimeError("manager did not acknowledge a clean bounded shutdown")
            self.result["persisted"] = read_json(self.state / "manager.json")
            if self.result["persisted"].get("runtime_active") is not False:
                raise RuntimeError("clean controller shutdown did not clear its own active marker")
            if any(not select.select([fd], [], [], 0)[0] for _, fd in self.worker_pins.values()):
                raise RuntimeError("native worker remained after clean shutdown")
            remaining = [record for pid, (fd, record) in self.tracked.items()
                         if pid in self.manager_descendants and not select.select([fd], [], [], 0)[0]]
            if remaining or any(safe.cgroup_pids(scope["ControlGroup"]) for scope in self.scopes.values()):
                raise RuntimeError("manager reported clean exit but native descendants/scopes still require external cleanup")
            self.result["status"] = "COMPLETED_NATIVE_VISUAL_REVIEW_REQUIRED"
        except BaseException as error:
            self.result["error"] = f"{type(error).__name__}: {error}"
        finally:
            self.result["shutdown_kind"] = "manager TERM clean_exit required; external fallback never native PASS"
            self.result.update(safe.cleanup_owned(self.children, self.tracked, self.scopes, self.env))
            for _, fd in self.worker_pins.values():
                os.close(fd)
            if self.manager_pin:
                os.close(self.manager_pin[1])
            try:
                self.result["protected_after"] = protected_snapshot(self.data["protected_state"])
                if self.result["protected_after"] != self.result.get("protected_before"):
                    raise RuntimeError("protected Clock state changed")
            except BaseException as error:
                self.result["protected_error"] = str(error); self.result["status"] = "FAIL"
            if self.result["cleanup_errors"] or self.result["owned_descendant_leaks"]:
                self.result["status"] = "FAIL"
            if self.interrupts.received:
                self.result["status"] = "FAIL"
            self.result["wall_seconds"] = time.monotonic() - started
            safe.save(self.args.output / "summary.json", self.result)
            shutil.rmtree(runtime)
        return 0 if self.result["status"] == "COMPLETED_NATIVE_VISUAL_REVIEW_REQUIRED" else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", type=Path, required=True, help="private exact binary/project/protected-state JSON")
    parser.add_argument("--output", type=Path, required=True, help="new absolute private evidence directory")
    parser.add_argument("--run", action="store_true", help="requires coordinator native slot; otherwise read-only preflight")
    args = parser.parse_args(); data = inputs(absolute(str(args.inputs)))
    if not args.output.is_absolute() or args.output.exists():
        parser.error("--output must be a new absolute directory")
    if not args.run:
        print("DRY RUN: input paths/hashes/types checked; no compositor/manager/GPU/audio launched")
        return 0
    for key in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY"):
        if not os.environ.get(key):
            parser.error(key + " is required")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("Linux pidfd APIs are required")
    os.umask(0o077); args.output.mkdir(mode=0o700)
    roots = [int(pid) for pid in protected_snapshot(data["protected_state"])]
    safe.PROTECTED = tuple(set(roots) | set(safe.descendants(roots)))
    safe.REGISTRY = args.output / "supervisor.json"; safe.save(safe.REGISTRY, {})
    read_fd, write_fd = os.pipe(); pid = os.fork()
    if pid == 0:
        os.close(write_fd)
        interrupts = Interrupts()
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, interrupts.handle)
        os._exit(Probe(args, data, read_fd, interrupts).run())
    os.close(read_fd)
    return safe.wait_supervisor(pid, safe.identity(pid), write_fd, RUN_SECONDS, safe.REGISTRY)


if __name__ == "__main__":
    sys.exit(main())
