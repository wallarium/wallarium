#!/usr/bin/python3
"""Finite private nested pointer→DOM→literal screenshot trial. Dry-run by default."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
# -I deliberately omits script directories. Only this frozen repository's tools are imported.
sys.path.insert(0, str(ROOT / "tools"))
import manager_probe as manager
import audio_daily_probe as safe

SPEC = importlib.util.spec_from_file_location("pointer_ledger_model", Path(__file__).with_name("ledger_model.py"))
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)
RUN_SECONDS = 125
PRIVATE_CONFIG = (safe.CONFIG + '\nlayout { background-color "#000000"; }\n'
                  'output "winit" { backdrop-color "#000000"; }\nanimations { off }\n')


def sha(path):
    return safe.fingerprint(path)


class NotYetLiteral(Exception):
    """Only a complete uniform opaque startup clear may wait for authored pixels."""


def binary(value):
    if set(value) != {"path", "sha256"}:
        raise ValueError("exact binary path/hash required")
    path = manager.absolute(value["path"])
    if sha(path) != value["sha256"]:
        raise ValueError("binary hash mismatch")
    return {"path": path, "sha256": value["sha256"]}


def inputs(path):
    data = manager.read_json(path)
    keys = {"version", "engine", "helper", "client", "niri", "ffmpeg", "runtime", "assets",
            "protected_state", "fixture", "client_cpu_receipt"}
    if set(data) != keys or data["version"] != 1:
        raise ValueError("invalid explicit pointer trial input schema")
    for role in ("engine", "helper", "client", "niri", "ffmpeg"):
        data[role] = binary(data[role])
    if Path(shutil.which("niri") or "").resolve() != data["niri"]["path"]:
        raise ValueError("shared niri IPC helper PATH differs from pinned executable")
    runtime = data["runtime"]
    if set(runtime) != {"path", "libcef_sha256"}: raise ValueError("runtime path/libcef hash required")
    data["runtime"] = manager.absolute(runtime["path"])
    data["runtime_libcef_sha256"] = runtime["libcef_sha256"]
    if sha(data["runtime"] / "libcef.so") != runtime["libcef_sha256"]: raise ValueError("runtime libcef mismatch")
    cpu_input = binary(data["client_cpu_receipt"])
    data["client_cpu_receipt"] = cpu_input["path"]
    data["client_cpu_sha256"] = cpu_input["sha256"]
    for key in ("assets", "protected_state"):
        data[key] = manager.absolute(data[key])
    cpu = manager.read_json(data["client_cpu_receipt"])
    if cpu.get("status") != "FAKE_SERVER_CPU_PASS" or cpu.get("bindings", {}).get("client", {}).get("sha256") != data["client"]["sha256"]:
        raise ValueError("client lacks matching successful fake-server CPU receipt")
    build_binding = cpu.get("bindings", {}).get("build_receipt", {})
    build_path = manager.absolute(build_binding.get("path", ""))
    if build_path != data["client"]["path"].parent / "build-receipt.json" or sha(build_path) != build_binding.get("sha256"):
        raise ValueError("client CPU receipt build binding mismatch")
    data["client_build_receipt"] = build_binding
    fixture = data["fixture"]
    if set(fixture) != {"path", "sha256"} or set(fixture["sha256"]) != {"index.html", "ledger.js", "new.html"}:
        raise ValueError("exact accepted three-file ledger fixture required")
    fixture["path"] = manager.absolute(fixture["path"])
    for name, digest in fixture["sha256"].items():
        if sha(fixture["path"] / name) != digest:
            raise ValueError("fixture input hash mismatch")
    return data


class PointerProbe(manager.Probe):
    def __init__(self, args, data, pipe, interrupts):
        super().__init__(args, data, pipe, interrupts)
        self.engines = {}
        self.niri_pin = None
        self.capture_index = 0
        self.seen_helpers = {}
        self.source_inputs = {str(Path(__file__).resolve()): sha(Path(__file__)),
                              str(Path(model.__file__).resolve()): sha(Path(model.__file__))}
        self.result.update(driver_sha256=sha(Path(__file__)), model_sha256=sha(Path(model.__file__)),
                           reused_helpers={str(Path(module.__file__).resolve()): sha(Path(module.__file__))
                                           for module in (manager, safe, manager.trial)},
                           client_sha256=data["client"]["sha256"], stages=[], input_batches=[], captures=[],
                           host_cursor_position="NOT_OBSERVABLE_NO_PASSIVE_NIRI_IPC; not asserted unchanged",
                           ordinary_onpaint_vs_startup_snapshot="NOT_DISCRIMINATED_BY_SCREENSHOT; separate direct API oracle",
                           common_event_trace="NOT_COLLECTED; trusted DOM/pixels are end-to-end evidence")
        self.result.update(client_cpu_receipt={"path": str(data["client_cpu_receipt"]), "sha256": data["client_cpu_sha256"]},
                           client_build_receipt=data["client_build_receipt"], runtime_libcef_sha256=data["runtime_libcef_sha256"],
                           fixture_inputs={str(data["fixture"]["path"] / name): digest for name, digest in data["fixture"]["sha256"].items()})
        self.result["private_config"] = {"text": PRIVATE_CONFIG, "sha256": hashlib.sha256(PRIVATE_CONFIG.encode()).hexdigest()}

    def tick(self):
        super().tick()
        if self.niri_pin and not manager.live(*self.niri_pin):
            raise RuntimeError("owned nested compositor lifetime changed")
        for record, fd in self.engines.values():
            if not manager.live(record, fd):
                raise RuntimeError("owned engine ended before current stage completed")
        files = [p for p in self.args.output.iterdir() if p.is_file() and p.suffix in (".log", ".png", ".rgba")]
        if len(files) > 200 or sum(p.stat().st_size for p in files) > 256 << 20:
            raise RuntimeError("aggregate native evidence cap exceeded")

    def bounded_command(self, argv, label, env, seconds=3):
        self.tick()
        left = min(seconds, self.deadline - time.monotonic())
        if left <= 0:
            raise TimeoutError("aggregate command deadline")
        path = self.args.output / f"{label}.log"
        with path.open("xb") as log:
            child = subprocess.Popen([str(n) for n in argv], env=env, stdin=subprocess.DEVNULL,
                                     stdout=log, stderr=subprocess.STDOUT)
        self.children.append(child)
        safe.registry_update(children=self.children)
        until = time.monotonic() + left
        while child.poll() is None:
            self.tick()
            if time.monotonic() >= until or path.stat().st_size > 1 << 20:
                raise TimeoutError("command exceeded bounded wall/diagnostic budget")
            time.sleep(.01)
        if child.returncode != 0 or time.monotonic() > until:
            raise RuntimeError(f"command failed ({label}): {child.returncode}")
        return path

    def output_metadata(self):
        self.tick()
        if not safe.owned_socket_peer(Path(self.nested["NIRI_SOCKET"]), self.niri_record):
            raise RuntimeError("private IPC peer changed")
        outputs = safe.ipc(self.nested, "outputs")
        active = [(name, value) for name, value in outputs.items() if value.get("current_mode") is not None]
        if len(active) != 1 or active[0][0] != self.output:
            raise RuntimeError("single active output changed")
        value = active[0][1]
        logical = value.get("logical") or {}
        if logical.get("scale") != 1.0 or (logical.get("x"), logical.get("y")) != (0, 0):
            raise ValueError("native recipe supports observed scale1 origin0 only")
        size = logical.get("width"), logical.get("height")
        if any(type(n) is not int or not 384 <= n <= 16384 for n in size) or size[0] * size[1] * 4 > model.MAX_RGBA:
            raise ValueError("native output outside finite literal oracle budget")
        return value, size

    def window(self, engine):
        self.tick()
        record, fd = self.engines[engine.pid]
        matches = [row for row in safe.ipc(self.nested, "windows") if row.get("pid") == engine.pid]
        if len(matches) != 1 or not manager.live(record, fd):
            raise RuntimeError("exact own Preview window not uniquely mapped")
        return matches[0]

    def source(self, engine):
        self.tick()
        helpers = self.observed_helpers(self.engines[engine.pid][0])
        if len(helpers) != 1:
            raise RuntimeError("expected exactly one own main CEF helper with matching ELF/scope")
        helper = helpers[0]
        library = (self.data["runtime"] / "libcef.so").stat()
        with Path(f"/proc/{helper['pid']}/maps").open("rb") as stream: maps = stream.read((1 << 20) + 1)
        if len(maps) > 1 << 20: raise RuntimeError("helper maps cap")
        matching = []
        for line in maps.decode().splitlines():
            fields = line.split(maxsplit=5)
            if len(fields) != 6 or fields[1] != "r-xp" or fields[5] != "/runtime/libcef.so": continue
            major, minor = (int(n, 16) for n in fields[3].split(":"))
            if (major, minor, int(fields[4])) == (os.major(library.st_dev), os.minor(library.st_dev), library.st_ino): matching.append(line)
        if len(matching) != 1: raise RuntimeError("actual helper executable libcef mapping differs from pinned runtime inode")
        helper["verified_libcef_mapping"] = matching[0]
        key = tuple(helper[k] for k in ("pid", "starttime", "exe"))
        previous = self.seen_helpers.setdefault(engine.pid, key)
        if key != previous: raise RuntimeError("phase main helper lifetime changed")
        return helper

    def launch_engine(self, label, kind, pointer):
        argv = [self.data["engine"]["path"], kind, self.project, "--assets", self.data["assets"],
                "--web-helper", self.data["helper"]["path"], "--web-runtime", self.data["runtime"],
                "--pointer", pointer, "--mute", "--fps", "30"]
        if kind == "preview": argv += ["--size", "512x384", "--duration", "20"]
        else: argv += ["--monitor", self.output, "--forever"]
        with (self.args.output / f"{label}-engine.log").open("xb") as log:
            engine = subprocess.Popen([str(n) for n in argv], env=self.env, stdin=subprocess.DEVNULL,
                                      stdout=log, stderr=subprocess.STDOUT)
        self.children.append(engine); safe.registry_update(children=self.children)
        record = safe.identity(engine.pid)
        pin = safe.pin_discovered(record, lambda row: row["ppid"] == os.getpid())
        if pin is None or sha(Path(f"/proc/{engine.pid}/exe")) != self.data["engine"]["sha256"]:
            if pin: os.close(pin[0])
            raise RuntimeError("newly spawned engine pin/ELF failed")
        self.engines[engine.pid] = record, pin[0]
        if kind == "preview":
            until = min(self.deadline, time.monotonic() + 5)
            while time.monotonic() < until:
                self.tick()
                rows = [row for row in safe.ipc(self.nested, "windows") if row.get("pid") == engine.pid]
                if len(rows) == 1: break
                time.sleep(.02)
            else: raise TimeoutError("own Preview window did not appear")
            row = self.window(engine)
            self.bounded_command([self.data["niri"]["path"], "msg", "action", "fullscreen-window", "--id", row["id"]],
                                 label + "-fullscreen", self.nested)
            until = min(self.deadline, time.monotonic() + 3)
            while time.monotonic() < until:
                output, _ = self.output_metadata()
                try:
                    model.content_geometry(self.window(engine), output, engine.pid)
                    break
                except ValueError:
                    time.sleep(.02)
            else: raise TimeoutError("actual Preview content geometry did not reach full output")
        until = min(self.deadline, time.monotonic() + 8)
        while time.monotonic() < until:
            self.tick(); helpers = self.observed_helpers(record)
            if len(helpers) > 1: raise RuntimeError("multiple own main helpers during startup")
            if len(helpers) == 1:
                self.source(engine); break
            time.sleep(.02)
        else: raise TimeoutError("owned main helper startup observation deadline")
        return engine

    def stop_engine(self, engine):
        self.tick()
        own = safe.descendants([engine.pid])
        selected = {pid: value for pid, value in self.tracked.items() if pid in own}
        scopes = {unit: scope for unit, scope in self.scopes.items()
                  if set(safe.cgroup_pids(scope["ControlGroup"])) & set(own)}
        # Include reparented members of already proven owned scopes, never unrelated phase roots.
        members = set().union(*(set(safe.cgroup_pids(scope["ControlGroup"])) for scope in scopes.values())) if scopes else set()
        selected.update({pid: value for pid, value in self.tracked.items() if pid in members})
        record, fd = self.engines[engine.pid]
        duplicates = {pid: (os.dup(value[0]), value[1]) for pid, value in selected.items()}
        result = safe.cleanup_owned([engine], duplicates, scopes, self.env)
        exited = bool(select.select([fd], [], [], 0)[0])
        self.event("owned-phase-retired", engine=record, retirement=result)
        if not exited or result["cleanup_errors"] or result["owned_descendant_leaks"]:
            raise RuntimeError("owned phase did not retire within bounded cleanup")
        for pid in selected: os.close(self.tracked.pop(pid)[0])
        for unit in scopes: self.scopes.pop(unit, None)
        self.engines.pop(engine.pid); os.close(fd)

    def capture(self, label, engine, preview, startup=False):
        self.tick(); output, size = self.output_metadata()
        geometry = self.window(engine) if preview else None
        if preview: model.content_geometry(geometry, output, engine.pid)
        helper = self.source(engine)
        self.capture_index += 1
        if self.capture_index > 64: raise RuntimeError("native screenshot count cap64")
        retained = sum(p.stat().st_size for p in self.args.output.iterdir()
                       if p.is_file() and p.suffix in (".log", ".png", ".rgba"))
        if retained + size[0] * size[1] * 4 + (33 << 20) > 256 << 20:
            raise RuntimeError("insufficient bounded evidence budget for next capture")
        prefix = f"{self.capture_index:03}-{label}"
        png, raw = self.args.output / (prefix + ".png"), self.args.output / (prefix + ".rgba")
        audit = {"label": label, "engine": self.engines[engine.pid][0], "helper": helper,
                 "geometry": geometry, "output": output, "cursor_overlay": False}
        safe.screenshot_action(self.nested, png, audit)
        until = min(self.deadline, time.monotonic() + 1)
        while time.monotonic() < until:
            self.tick()
            if png.exists():
                with png.open("rb") as stream: image = stream.read((32 << 20) + 1)
                if len(image) > 32 << 20: raise RuntimeError("screenshot compressed cap")
                if image[-12:] == b"\0\0\0\0IEND\xaeB`\x82": break
            time.sleep(.01)
        else: raise TimeoutError("screenshot did not complete")
        if (len(image) < 36 or image[:8] != b"\x89PNG\r\n\x1a\n" or image[12:16] != b"IHDR" or
                struct.unpack(">II", image[16:24]) != size):
            raise ValueError("screenshot physical extent differs from scale1 logical output")
        self.bounded_command([self.data["ffmpeg"]["path"], "-nostdin", "-v", "error", "-threads", "1", "-i", png,
                              "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", raw], prefix + "-decode", self.env, 2)
        if raw.stat().st_size != size[0] * size[1] * 4: raise ValueError("decoded screenshot extent mismatch")
        pixels = raw.read_bytes()
        audit.update(png_sha256=sha(png), rgba_sha256=sha(raw), snapshot_observed_monotonic=time.monotonic())
        self.result["captures"].append(audit)
        after_helper = self.source(engine)
        if any(helper[key] != after_helper[key] for key in ("pid", "starttime", "exe", "scope")):
            raise RuntimeError("helper identity changed across literal screenshot")
        after_geometry = self.window(engine) if preview else None
        if preview: model.content_geometry(after_geometry, output, engine.pid)
        audit["geometry_after"] = after_geometry
        stable_keys = ("id", "pid", "workspace_id", "layout")
        if self.output_metadata()[0] != output or (preview and any(after_geometry[k] != geometry[k] for k in stable_keys)):
            raise RuntimeError("native output/content geometry changed across capture")
        try:
            ledger = model.decode(pixels, size)
        except ValueError as error:
            audit["literal_error"] = str(error)
            if startup and any(pixels.count(color) == size[0] * size[1] for color in (b"\0\0\0\xff", model.BACKGROUND)):
                raise NotYetLiteral("uniform opaque initial clear; not authored readiness") from error
            raise
        audit.update(ledger=ledger, all_pixels_literal=True)
        return ledger

    def await_ledger(self, label, engine, preview, predicate, seconds=5, startup=False):
        until = min(self.deadline, time.monotonic() + seconds)
        last = None
        while time.monotonic() < until:
            try:
                last = self.capture(label, engine, preview, startup)
                if predicate(last):
                    if time.monotonic() > until: raise TimeoutError("late pixel success")
                    return last
            except NotYetLiteral as error:
                self.event("not-yet-literal-ledger", label=label, error=str(error))
            self.tick(); time.sleep(.02)
        raise TimeoutError(f"{label} ledger deadline, last={last}")

    def inject(self, label, events):
        self.tick(); _, size = self.output_metadata()
        if not safe.owned_socket_peer(Path(self.nested["WAYLAND_DISPLAY"]), self.niri_record):
            raise RuntimeError("private Wayland peer changed")
        record, fd = self.niri_pin
        if not manager.live(record, fd): raise RuntimeError("owned compositor lifetime changed")
        argv = [self.data["client"]["path"], "--socket", self.nested["WAYLAND_DISPLAY"],
                "--pid", record["pid"], "--start", record["starttime"], "--exe", record["exe"],
                "--width", size[0], "--height", size[1], "--deadline-ms", "2000", "--events", events]
        log = self.bounded_command(argv, label + "-client", self.env)
        value = json.loads(log.read_text())
        count = len(events.split(","))
        if (value.get("actions_marshaled") != count or value.get("actions_sync_completed") != count or
                value.get("completed_sync") is not True or value.get("dom_verified") is not False or
                value.get("pixels_verified") is not False):
            raise RuntimeError("client did not complete the exact submitted batch")
        self.result["input_batches"].append({"label": label, "argv": [str(n) for n in argv],
                                            "client_report": value, "client_sha256": sha(self.data["client"]["path"])})

    def positive(self, label, engine, preview):
        initial = self.await_ledger(label + "-initial", engine, preview,
                                    lambda row: row["total"] <= 4 and all(r[0] in (1, 5) for r in row["events"]), 10, True)
        self.inject(label + "-park", "move:320:240,move:352:272")
        parked = self.await_ledger(label + "-parked", engine, preview,
                                  lambda row: row["total"] > initial["total"] and row["total"] <= 8 and
                                  any(r[0] == 1 and r[3:5] == [352, 272] for r in row["events"]) and
                                  all(r[0] in (1, 5) for r in row["events"]))
        self.inject(label + "-click", "move:32:48,down,up")
        clicked = self.await_ledger(label + "-clicked", engine, preview,
                                   lambda row: row["total"] >= parked["total"] + 4)
        rows = model.click(parked, clicked)
        self.result["stages"].append({"stage": label, "status": "TRUSTED_DOM_AND_LITERAL_SCREENSHOT_PASS",
                                      "before": parked, "after": clicked, "exact_suffix": rows})
        return clicked

    def exercise(self):
        preview = self.launch_engine("preview", "preview", "on")
        self.positive("preview", preview, True); self.stop_engine(preview)
        background = self.launch_engine("background", "background", "on")
        background_before = self.positive("background", background, False)
        occluder = self.launch_engine("occluder", "preview", "on")
        self.positive("occluder-foreground", occluder, True)
        self.stop_engine(occluder)
        began = time.monotonic(); observations = []
        while len(observations) < 2 or time.monotonic() - began < .7:
            if time.monotonic() - began > 5: raise TimeoutError("revealed background observation deadline")
            background_after = self.capture("background-revealed", background, False)
            hover = model.no_click_edges(background_before, background_after)
            observations.append({"ledger": background_after, "retained_hover_map_unmap_rows": hover,
                                 "completed_monotonic": time.monotonic()})
        if time.monotonic() - began > 5: raise TimeoutError("late revealed background observation")
        self.result["stages"].append({"stage": "occluded-background", "status": "NO_BACKGROUND_CLICK_EDGES",
                                      "before": background_before, "after": background_after,
                                      "observation_seconds": time.monotonic() - began,
                                      "observations": observations})
        self.stop_engine(background)
        passthrough = self.launch_engine("passthrough", "background", "off")
        zero = self.await_ledger("passthrough-baseline", passthrough, False, lambda row: row["total"] == 0, 10, True)
        self.inject("passthrough", "move:320:240,move:352:272,move:32:48,down,up")
        # Bounded observation window, not a guessed sleep for positive readiness.
        began = time.monotonic(); observations = []
        while len(observations) < 2 or time.monotonic() - began < .7:
            if time.monotonic() - began > 5: raise TimeoutError("passthrough observation deadline")
            row = self.capture("passthrough-after", passthrough, False)
            if row != zero: raise RuntimeError("passthrough delivered a native DOM event")
            observations.append(row)
        if time.monotonic() - began > 5: raise TimeoutError("late passthrough observation")
        self.result["stages"].append({"stage": "passthrough", "status": "ZERO_NATIVE_DOM_EVENTS",
                                      "observation_seconds": time.monotonic() - began, "observations": len(observations)})
        self.stop_engine(passthrough)

    def run(self):
        started = time.monotonic()
        runtime = Path(tempfile.mkdtemp(prefix="wlr-pointer-native-", dir="/tmp")); runtime.chmod(0o700)
        try:
            self.result["protected_before"] = manager.protected_snapshot(self.data["protected_state"])
            roots = [int(pid) for pid in self.result["protected_before"]]
            safe.PROTECTED = tuple(set(roots) | set(safe.descendants(roots)))
            self.project = self.args.output / "private-project"; self.project.mkdir(mode=0o700)
            for name in self.data["fixture"]["sha256"]:
                shutil.copy2(self.data["fixture"]["path"] / name, self.project / name)
                if sha(self.project / name) != self.data["fixture"]["sha256"][name]: raise RuntimeError("staged fixture mismatch")
            (self.project / "project.json").write_text('{"type":"web","file":"index.html"}\n')
            original_config = safe.CONFIG
            try:
                safe.CONFIG = PRIVATE_CONFIG  # Private child-process value; shared source stays unchanged.
                self.start_nested(runtime)
            finally:
                safe.CONFIG = original_config
            if self.output != "winit": raise RuntimeError("private backdrop config output identity differs")
            pin = safe.pin_discovered(self.niri_record, lambda row: row["ppid"] == os.getpid())
            if pin is None or sha(Path(f"/proc/{self.niri_record['pid']}/exe")) != self.data["niri"]["sha256"]:
                if pin: os.close(pin[0])
                raise RuntimeError("new nested compositor ownership/ELF mismatch")
            self.niri_pin = self.niri_record, pin[0]
            pair = safe.own_socket_pair(runtime, self.niri_record["pid"], set(), expected=self.niri_record)
            if pair != (Path(self.nested["NIRI_SOCKET"]), Path(self.nested["WAYLAND_DISPLAY"])):
                raise RuntimeError("both private endpoints not bound to owned nested compositor")
            self.result["endpoint_pair"] = [str(p) for p in pair]
            self.output_metadata(); self.exercise()
            self.result["status"] = "NATIVE_POINTER_DOM_PIXEL_PASS_HOST_CURSOR_NOT_OBSERVED"
        except BaseException as error:
            self.result["error"] = f"{type(error).__name__}: {error}"
        finally:
            try:
                self.result.update(safe.cleanup_owned(self.children, self.tracked, self.scopes, self.env))
            except BaseException as error:
                self.result.update(status="FAIL", cleanup_errors=[repr(error)], owned_descendant_leaks="UNCONFIRMED")
            for _, fd in self.engines.values(): os.close(fd)
            if self.niri_pin: os.close(self.niri_pin[1])
            try:
                self.result["protected_after"] = manager.protected_snapshot(self.data["protected_state"])
                if self.result["protected_after"] != self.result.get("protected_before"):
                    raise RuntimeError("protected host wallpaper/process state changed")
                for path, digest in self.result["reused_helpers"].items():
                    if sha(Path(path)) != digest: raise RuntimeError("reused helper source changed")
                for role in ("engine", "helper", "client", "niri", "ffmpeg"):
                    if sha(self.data[role]["path"]) != self.data[role]["sha256"]: raise RuntimeError("pinned binary changed")
                for path, digest in self.source_inputs.items():
                    if sha(Path(path)) != digest: raise RuntimeError("native driver/model source changed")
                for path, digest in self.result["fixture_inputs"].items():
                    if sha(Path(path)) != digest or sha(self.project / Path(path).name) != digest:
                        raise RuntimeError("source/staged fixture changed")
                if sha(self.data["runtime"] / "libcef.so") != self.data["runtime_libcef_sha256"]:
                    raise RuntimeError("runtime libcef changed")
                if sha(self.data["client_cpu_receipt"]) != self.data["client_cpu_sha256"]:
                    raise RuntimeError("client CPU receipt changed")
                if sha(Path(self.data["client_build_receipt"]["path"])) != self.data["client_build_receipt"]["sha256"]:
                    raise RuntimeError("client build receipt changed")
            except BaseException as error:
                self.result["post_error"] = str(error); self.result["status"] = "FAIL"
            if self.result["cleanup_errors"] or self.result["owned_descendant_leaks"] or self.interrupts.received:
                self.result["status"] = "FAIL"
            self.result["wall_seconds"] = time.monotonic() - started
            endpoints = [str(p) for p in runtime.glob("*") if p.is_socket()]
            self.result["endpoint_paths_remaining_before_rmtree"] = endpoints
            self.result["private_runtime_exists_before_rmtree"] = runtime.exists()
            if endpoints: self.result["status"] = "FAIL"
            if not self.result["cleanup_errors"] and not self.result["owned_descendant_leaks"]:
                try: shutil.rmtree(runtime)
                except OSError as error:
                    self.result["runtime_cleanup_error"] = repr(error); self.result["status"] = "FAIL"
            self.result["private_runtime_exists_after_rmtree"] = runtime.exists()
            safe.save(self.args.output / "summary.json", self.result)
        return 0 if self.result["status"].startswith("NATIVE_POINTER_DOM_PIXEL_PASS") else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--run", action="store_true", help="requires a separately reserved ENV native/input slot")
    args = parser.parse_args(); data = inputs(manager.absolute(args.inputs))
    if not args.output.is_absolute() or args.output.exists(): parser.error("new absolute output required")
    if not args.run:
        print("DRY RUN only: binary/fixture/CPU receipt inputs checked; native/input NOT_RUN")
        return 0
    if not all(os.environ.get(key) for key in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY")):
        parser.error("explicit inherited host endpoint required solely to spawn owned nested window")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("pidfd APIs required")
    os.umask(0o077); args.output.mkdir(mode=0o700)
    roots = [int(pid) for pid in manager.protected_snapshot(data["protected_state"])]
    safe.PROTECTED = tuple(set(roots) | set(safe.descendants(roots)))
    safe.REGISTRY = args.output / "supervisor.json"; safe.save(safe.REGISTRY, {})
    read_fd, write_fd = os.pipe(); pid = os.fork()
    if pid == 0:
        os.close(write_fd); interrupts = manager.Interrupts()
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP): signal.signal(sig, interrupts.handle)
        os._exit(PointerProbe(args, data, read_fd, interrupts).run())
    os.close(read_fd)
    return safe.wait_supervisor(pid, safe.identity(pid), write_fd, RUN_SECONDS, safe.REGISTRY)


if __name__ == "__main__":
    sys.exit(main())
