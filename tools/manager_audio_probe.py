#!/usr/bin/python3
"""Bounded real manager audio handoff; dry-run default, assigned native slot only.

Reuses the accepted manager supervisor and fixed known-tone spectrum oracle.
"""
import argparse
import json
import math
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import time

import manager_probe as manager
import audio_daily_probe as safe
from audio_continuity_probe import analyze
from audio_daily_video_session_probe import defaults, inventory, module_identity


def inputs(path):
    value = manager.read_json(path)
    if set(value) != {"version", "manager_inputs", "peer_scene", "observer"} or value["version"] != 1:
        raise ValueError("invalid manager audio input fields")
    data = manager.inputs(manager.absolute(value["manager_inputs"]))
    peer = manager.absolute(value["peer_scene"])
    if peer == data["scene_project"] or manager.read_json(peer / "project.json").get("type") != "scene":
        raise ValueError("peer must be a distinct first-party scene root")
    observer = value["observer"]
    if set(observer) != {"path", "sha256"} or not re.fullmatch("[0-9a-f]{64}", observer["sha256"]):
        raise ValueError("observer requires exact ELF path/hash")
    observer = {**observer, "path": manager.absolute(observer["path"])}
    with observer["path"].open("rb") as stream:
        if stream.read(4) != b"\x7fELF":
            raise ValueError("observer is not an ELF")
    if safe.fingerprint(observer["path"]) != observer["sha256"]:
        raise ValueError("observer ELF hash mismatch")
    data.update(peer_scene=peer, observer=observer)
    return data


def census(streams, sink_index, allowed, leases, expected_group, live_allowed=None):
    """Pure strict sampled census; never a claim of continuous server observation."""
    live_allowed = allowed if live_allowed is None else live_allowed
    for row in streams:
        pid = str(row.get("properties", {}).get("application.process.id", ""))
        if pid in live_allowed and str(row.get("sink")) != str(sink_index):
            raise RuntimeError("exact live owned worker routed a native stream outside the private sink")
    own = [row for row in streams if str(row.get("sink")) == str(sink_index)]
    if len(own) > 1 or sum(bool(value) for value in leases.values()) > 1:
        raise RuntimeError("observed overlapping native streams or group leases")
    for row in own:
        properties = row.get("properties", {})
        pid = str(properties.get("application.process.id", ""))
        if pid not in allowed:
            raise RuntimeError("foreign/unknown stream in the owned test sink")
        if expected_group is not None and properties.get("wallarium.group") != expected_group:
            raise RuntimeError("native stream has the wrong exact playback group")
    return own


def lease_witness(record, fd, runtime, identity):
    if not manager.live(record, fd):
        return None
    directory = runtime / "wallarium-audio"
    for path in (Path("/proc") / str(record["pid"]) / "fd").iterdir():
        try:
            target = Path(os.readlink(path))
            if target.parent != directory or not re.fullmatch(r"[0-9a-f]{16}\.lock", target.name):
                continue
            info = (path.parent.parent / "fdinfo" / path.name).read_text()
            if not any("ADVISORY" in line and "WRITE" in line and f" {record['pid']} " in line
                       for line in info.splitlines() if line.startswith("lock:")):
                continue
            with path.open("rb") as stream:
                metadata = os.fstat(stream.fileno())
                data = stream.read(8193)
            if (not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1
                    or metadata.st_uid != os.getuid() or metadata.st_mode & 0o077 or data != identity):
                continue
            if manager.live(record, fd):
                return "wlr-" + target.stem
        except (FileNotFoundError, ProcessLookupError):
            continue
    return None


def handoff_retired(old_exited, new_row, project):
    if not old_exited:
        raise RuntimeError("new confirmation preceded exact old worker exit")
    manager.require_active(new_row, project)


def complete_rows(path):
    data = path.read_bytes()
    if len(data) > 4 << 20:
        raise RuntimeError("bounded observer output exceeded 4 MiB")
    # Observer flushes newline-terminated records. An in-progress final line is
    # retained on disk, never misclassified as a complete readiness observation.
    return [json.loads(line) for line in data.split(b"\n")[:-1] if line.strip()]


def require_pcm_before_handoff(analysis, handoff_wall_ns):
    start = analysis.get("scored_start_wall_ms")
    if (isinstance(start, bool) or not isinstance(start, (int, float))
            or not math.isfinite(start) or not start < handoff_wall_ns / 1e6):
        raise RuntimeError("PCM readiness was not proven before the actual handoff")


def require_continuity(analysis):
    status = analysis.get("status")
    if status != "NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN":
        raise RuntimeError(f"actual handoff continuity is {status}; preserved without threshold changes")


class AudioProbe(manager.Probe):
    def __init__(self, *args, sink, sink_index, group, **kwargs):
        super().__init__(*args, **kwargs)
        self.sink, self.sink_index, self.group = sink, sink_index, group
        self.group_token = None
        self.observe_enabled = False
        self.samples = []
        self.result.update(audio_driver_sha256=safe.fingerprint(Path(__file__)),
                           observer_sha256=self.data["observer"]["sha256"],
                           audio_scope="sampled lease/native exclusivity; fixed FFT continuity scored separately")

    def run(self):
        try:
            return super().run()
        finally:
            safe.save(self.args.output / "audio-census.json", self.samples)
            if hasattr(self, "boundaries"):
                safe.save(self.args.output / "audio-boundaries.json", self.boundaries)

    def assignment(self, output, project):
        value = super().assignment(output, project)
        value["audio"] = {"mute": False, "volume": 100, "sink": self.sink, "group": self.group}
        return value

    def request(self, *args, **kwargs):
        result = super().request(*args, **kwargs)
        for row in result.get("outputs", []):
            if row.get("worker") is not None:
                self.pin_worker(row)
        return result

    def tick(self):
        super().tick()
        if self.observe_enabled:
            self.observe_audio()

    def observe_audio(self):
        for name in ("monitor.jsonl", "observer.log"):
            path = self.args.output / name
            if path.exists() and path.stat().st_size > 4 << 20:
                raise RuntimeError("observer output exceeded bounded 4 MiB per file")
        leases = {}
        for record, fd in self.worker_pins.values():
            token = lease_witness(record, fd, Path(self.env["XDG_RUNTIME_DIR"]),
                                  b"explicit\0" + self.group.encode())
            leases[str(record["pid"])] = token
            if token:
                if self.group_token is not None and self.group_token != token:
                    raise RuntimeError("explicit group routed to different lease identities")
                self.group_token = token
        streams = inventory("sink-inputs", self.env)
        allowed = {str(record["pid"]) for record, _ in self.worker_pins.values()}
        live_allowed = {str(record["pid"]) for record, fd in self.worker_pins.values()
                        if manager.live(record, fd)}
        own = census(streams, self.sink_index, allowed, leases, self.group_token, live_allowed)
        if len(self.samples) >= 4096:
            raise RuntimeError("bounded audio census exceeds 4096 observations")
        workers = {str(record["pid"]): {"request": request, "alive": manager.live(record, fd)}
                   for (_, request), (record, fd) in self.worker_pins.items()}
        self.samples.append({"monotonic": time.monotonic(), "wall_unix_ns": time.time_ns(),
                             "leases": leases, "own_sink_streams": own, "workers": workers})
        return own, leases

    def positive_owner(self, row, seconds=1.5):
        pid = str(row["worker"]["pid"])
        began = time.monotonic()
        positive = None
        while time.monotonic() < min(self.deadline, began + 5):
            self.tick()
            own, leases = self.observe_audio()
            if (len(own) == 1 and leases.get(pid) == self.group_token and self.group_token is not None
                    and str(own[0]["properties"].get("application.process.id")) == pid):
                positive = time.monotonic() if positive is None else positive
                if time.monotonic() - positive >= seconds:
                    self.event("positive-native-owner", worker=row["worker"], observed_seconds=seconds)
                    return
            else:
                positive = None
            time.sleep(.05)
        raise TimeoutError("no sustained actual lease + unique exact native owner")

    def pcm_before_handoff(self, log):
        until = min(self.deadline, time.monotonic() + 3)
        last = None
        while time.monotonic() < until:
            self.tick()
            now = time.time_ns()
            last = analyze(complete_rows(log), self.boundaries + [{"event":"stop_request","wall_unix_ns":now}])
            if last["status"] == "NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN":
                require_pcm_before_handoff(last, now)
                self.event("pcm-ready-before-handoff", wall_unix_ns=now,
                           scored_start_wall_ms=last["scored_start_wall_ms"])
                safe.save(self.args.output / "pcm-prefix-readiness.json", last)
                return
            time.sleep(.05)
        safe.save(self.args.output / "pcm-prefix-readiness.json", last)
        raise RuntimeError("initial PCM readiness not proven; refusing apply B")

    def exercise(self):
        observer = self.data["observer"]
        log = self.args.output / "monitor.jsonl"
        self.boundaries = [{"event": "start", "wall_unix_ns": time.time_ns()}]
        with log.open("wb") as stdout, (self.args.output / "observer.log").open("wb") as stderr:
            child = subprocess.Popen([str(observer["path"]), "--monitor", self.sink + ".monitor",
                                      "--duration", "40"], env=self.env, stdin=subprocess.DEVNULL,
                                     stdout=stdout, stderr=stderr)
        self.children.append(child)
        safe.registry_update(children=self.children)
        record = safe.identity(child.pid)
        pinned = safe.pin_discovered(record, lambda now: now["ppid"] == os.getpid())
        if pinned is None:
            raise RuntimeError("new observer could not be pinned")
        fd, record = pinned
        self.tracked[record["pid"]] = pinned
        if safe.fingerprint(Path("/proc") / str(record["pid"]) / "exe") != observer["sha256"]:
            raise RuntimeError("actual observer ELF differs")
        self.result["observer_identity"] = record
        self.observe_enabled = True
        self.apply(self.output, self.data["scene_project"])
        first = self.wait(self.output, lambda row: row["stage"] == manager.ACTIVE, 10)
        self.positive_owner(first)
        self.capture("audio-scene-a", first)
        old_record, old_fd = self.worker_pins[(first["worker"]["pid"], first["worker"]["request"])]
        self.pcm_before_handoff(log)
        handoff_wall_ns = time.time_ns()
        self.event("audio-handoff-apply", wall_unix_ns=handoff_wall_ns, old_worker=first["worker"])
        self.apply(self.output, self.data["peer_scene"])
        second = self.wait(self.output, lambda row: row["stage"] == manager.ACTIVE
                           and row.get("confirmed", {}).get("project") == str(self.data["peer_scene"]), 10)
        handoff_retired(not manager.live(old_record, old_fd), second, self.data["peer_scene"])
        self.event("audio-handoff-confirmed-old-exited", wall_unix_ns=time.time_ns(), worker=second["worker"])
        self.positive_owner(second)
        self.capture("audio-scene-b", second)
        self.boundaries.append({"event": "stop_request", "wall_unix_ns": time.time_ns()})
        self.request("stop", self.output)
        self.wait(self.output, lambda row: row["stage"] == "stopped", 10)
        # Require actual native stream/lease absence, not status alone.
        self.tick()
        own, leases = self.observe_audio()
        if own or any(leases.values()):
            raise RuntimeError("stopped worker retained native stream or group lease")
        until = min(self.deadline, time.monotonic() + 45)
        while child.poll() is None:
            self.tick()
            if time.monotonic() >= until:
                raise TimeoutError("finite observer did not finish")
            time.sleep(.1)
        if child.returncode != 0:
            raise RuntimeError("observer ended with an error")
        if log.stat().st_size > 4 << 20:
            raise RuntimeError("bounded observer output exceeded 4 MiB")
        rows = complete_rows(log)
        analysis = analyze(rows, self.boundaries)
        safe.save(self.args.output / "analysis.json", analysis)
        require_pcm_before_handoff(analysis, handoff_wall_ns)
        safe.save(self.args.output / "audio-census.json", self.samples)
        safe.save(self.args.output / "audio-boundaries.json", self.boundaries)
        self.result["audio_analysis"] = {key: analysis.get(key) for key in
            ("status", "max_adjacent_sum_D_ms", "observed_scored_seconds", "flags", "unknown")}
        require_continuity(analysis)


def wait_parent(pid, record, write_fd, duration, registry, interrupts):
    """One liveness-pipe owner; cancellation requests ordinary child cleanup first.

    Emergency discovery/retirement uses the accepted supervisor's exact-owned
    helpers. No stored PID, name match or unbounded wait grants signal authority.
    """
    deadline = time.monotonic() + duration + 45 + safe.CLEANUP_SECONDS
    cancelled = False
    def close_liveness():
        nonlocal write_fd
        if write_fd is not None:
            os.close(write_fd)
            write_fd = None
    try:
        while time.monotonic() < deadline:
            if interrupts.received and not cancelled:
                cancelled = True
                close_liveness()
                deadline = min(deadline, time.monotonic() + safe.CLEANUP_SECONDS + 2)
            waited, status = os.waitpid(pid, os.WNOHANG)
            if waited:
                return 1 if cancelled or interrupts.received else os.waitstatus_to_exitcode(status)
            time.sleep(.05)
        close_liveness()
        pins, errors = {}, []
        rows = safe.descendants([pid])
        try:
            current = safe.identity(pid)
            if safe.stable_identity(current, record):
                rows[pid] = current
        except OSError:
            pass
        journal = manager.read_json(registry) if registry.exists() else {}
        for saved in journal.get("children", []) + journal.get("tracked", []):
            try:
                current = safe.identity(saved["pid"])
                if safe.stable_identity(current, saved):
                    rows[current["pid"]] = current
            except OSError:
                pass
        for current in rows.values():
            try:
                pinned = safe.pin_discovered(current, lambda now: now == current)
                if pinned:
                    pins[current["pid"]] = pinned
            except OSError as error:
                errors.append(str(error))
        result = safe.cleanup_owned([], pins, journal.get("scopes", {}), dict(os.environ))
        result.update(reason="audio parent cancellation/deadline; exact-owned emergency cleanup",
                      discovery_errors=errors, interrupts=list(interrupts.received))
        until = time.monotonic() + 1
        while time.monotonic() < until:
            if os.waitpid(pid, os.WNOHANG)[0]:
                break
            time.sleep(.02)
        else:
            result["supervisor_not_reaped"] = True
        safe.save(registry.with_suffix(".watchdog.json"), result)
        return 1
    finally:
        close_liveness()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--run", action="store_true")
    args = parser.parse_args()
    data = inputs(manager.absolute(args.inputs))
    if not args.output.is_absolute() or args.output.exists() or not args.output.is_relative_to(safe.ROOT / "artifacts"):
        parser.error("output must be a new absolute directory beneath artifacts")
    if not args.run:
        print("DRY RUN: exact inputs checked; no compositor, manager, sink or observer launched")
        return 0
    if not all(os.environ.get(key) for key in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY")):
        parser.error("explicit graphical/audio environment required")
    parent_interrupts = manager.Interrupts()
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, parent_interrupts.handle)
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("Linux pidfd APIs required")
    os.umask(0o077)
    args.output.mkdir(mode=0o700)
    sink = f"wlr_audio_test_manager_{os.getpid()}_{time.monotonic_ns()}"
    group = f"manager-handoff-{os.getpid()}-{time.monotonic_ns()}"
    env = dict(os.environ)
    before = defaults(env)
    protected_before = manager.protected_snapshot(data["protected_state"])
    module = None
    status = 1
    report = {"status": "FAIL", "sink": sink, "group": group, "defaults_before": before,
              "protected_before": protected_before}
    try:
        parent_interrupts.checkpoint()
        if module_identity(inventory("sinks", env), inventory("modules", env), sink, None) is not None:
            raise RuntimeError("unique owned sink already exists")
        loaded = subprocess.check_output(["pactl", "load-module", "module-null-sink", "sink_name=" + sink,
                                          "rate=48000", "channels=2"], env=env, timeout=3, text=True).strip()
        if not loaded.isdecimal():
            raise RuntimeError("invalid own module ID")
        module = int(loaded)
        module_identity(inventory("sinks", env), inventory("modules", env), sink, module)
        sinks = [row for row in inventory("sinks", env) if row.get("name") == sink]
        if len(sinks) != 1:
            raise RuntimeError("exact owned sink unavailable")
        safe.PROTECTED = tuple(int(pid) for pid in manager.protected_snapshot(data["protected_state"]))
        safe.PROTECTED = tuple(set(safe.PROTECTED) | set(safe.descendants(safe.PROTECTED)))
        safe.REGISTRY = args.output / "supervisor.json"
        safe.save(safe.REGISTRY, {})
        parent_interrupts.checkpoint()
        read_fd, write_fd = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.close(write_fd)
            interrupts = manager.Interrupts()
            for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                signal.signal(sig, interrupts.handle)
            os._exit(AudioProbe(args, data, read_fd, interrupts, sink=sink,
                                sink_index=sinks[0]["index"], group=group).run())
        os.close(read_fd)
        status = wait_parent(pid, safe.identity(pid), write_fd, manager.RUN_SECONDS, safe.REGISTRY, parent_interrupts)
        report["child_status"] = status
    except BaseException as error:
        report["error"] = f"{type(error).__name__}: {error}"
        status = 1
    finally:
        try:
            owner = module_identity(inventory("sinks", env), inventory("modules", env), sink, module)
            if owner is not None:
                subprocess.run(["pactl", "unload-module", str(owner)], env=env, timeout=3, check=True, capture_output=True)
            if module_identity(inventory("sinks", env), inventory("modules", env), sink, module) is not None:
                raise RuntimeError("owned sink remained after cleanup")
            report["defaults_after"] = defaults(env)
            if report["defaults_after"] != before:
                raise RuntimeError("default devices changed")
            report["protected_after"] = manager.protected_snapshot(data["protected_state"])
            if report["protected_after"] != protected_before:
                raise RuntimeError("protected Clock identity changed")
            report["sink_cleanup"] = "verified absent"
        except BaseException as error:
            report["cleanup_error"] = str(error)
            status = 1
        if parent_interrupts.received:
            report["interrupts"] = parent_interrupts.received
            status = 1
        report["status"] = "COMPLETED_NATIVE_REVIEW_REQUIRED" if status == 0 else "FAIL"
        safe.save(args.output / "parent-audio-summary.json", report)
    return status


if __name__ == "__main__":
    sys.exit(main())
