#!/usr/bin/python3
"""Bounded controller-owned audio probe. Dry-run by default.

Historical FFT and manager_audio_probe.py are deliberately independent. A MATCH
here concerns a qualified captured interval, never physical speaker/scanout/A-V.
"""
import argparse
from array import array
import hashlib
import json
import math
import os
from pathlib import Path
import re
import select
import signal
import socket
import stat
import struct
import subprocess
import sys
import time
import wave

import manager_audio_probe as legacy
import manager_probe as manager
import audio_daily_probe as safe
from audio_daily_video_session_probe import defaults, inventory

RATE, FRAME_BYTES, SOURCE_FRAMES = 48_000, 8, 768_000
MAX_FRAMES, MAX_PAYLOAD, MAX_EVENTS, MAX_METADATA = 384_000, 3_072_000, 4096, 512 << 10
MARKER_START, MARKER_FRAMES, SEARCH_END = 144_000, 960, 168_000
QUAL_START, QUAL_END, TAIL = 144_960, 168_960, 48_000
N_MIN, N_MAX = 192_000, 312_000
RAW_SECONDS, RAW_WALL, RAW_CLEANUP, ARM_ACK, APPLY_AT = 7.5, 10., 3., .5, 4.
B_COMMAND_SLACK = .05
PROFILE = "lcg-native-pcm16-v1"
PROTOCOL = "4c5fbadf532497a8b28cf808a9154c54b1bcd006b7afb9f34f25e1b2d64de556"
SEEDS = {"A": (0x13579BDF, 0x2468ACE1), "B": (0xA5A55A5A, 0x5A5AA5A5)}
# The protected managed state snapshot, its SHA-256 and the operator reference that
# binds it are supplied per run (--protected-state/--protected-sha256/--protected-reference);
# the readiness envelope lives two levels above the reference. Unset until bind_protected().
PROTECTED_STATE = None
PROTECTED_SHA256 = None
PROTECTED_REFERENCE = None
ENVELOPE_PATH = None


class Unknown(RuntimeError):
    """Missing or unqualified evidence; never a continuity MATCH."""


def digest(data):
    return hashlib.sha256(data).hexdigest()


def bind_protected(state, sha256, reference):
    """Bind the run's protected managed state snapshot and its operator reference."""
    global PROTECTED_STATE, PROTECTED_SHA256, PROTECTED_REFERENCE, ENVELOPE_PATH
    if not isinstance(sha256, str) or re.fullmatch(r"[0-9a-f]{64}", sha256) is None:
        raise Unknown("protected state SHA-256 must be 64 lowercase hex digits")
    state, reference = Path(state), Path(reference)
    if not (state.is_absolute() and reference.is_absolute()):
        raise Unknown("protected state and reference paths must be absolute")
    PROTECTED_STATE = state
    PROTECTED_SHA256 = sha256
    PROTECTED_REFERENCE = reference
    ENVELOPE_PATH = PROTECTED_REFERENCE.parent.parent / "envelope.json"


def managed_protected_snapshot(path):
    """Exact managed desktop denylist, never process-signalling authority."""
    if path != PROTECTED_STATE or safe.fingerprint(path) != PROTECTED_SHA256:
        raise Unknown("protected managed Abstract state changed")
    state = manager.read_json(path)
    reference = manager.read_json(PROTECTED_REFERENCE)
    if (reference.get("status") != "FRESH_OPERATOR_VERIFIED_MANAGED_ABSTRACT"
            or reference.get("state_path") != str(path)
            or reference.get("state_sha256") != PROTECTED_SHA256
            or not isinstance(reference.get("expected_descendants"), dict)
            or not reference["expected_descendants"]):
        raise Unknown("fresh managed Abstract topology binding pending")
    records = state.get("rust_processes", [])
    owner = state.get("manager")
    if (state.get("phase") != "running" or len(records) != 2 or not isinstance(owner, dict)
            or {row.get("output") for row in records} != {"eDP-1", "HDMI-A-1"}
            or state.get("project") != reference.get("project")):
        raise Unknown("invalid protected managed Abstract owners")
    owners = [owner, *records]
    roots = [integer(row["pid"], "protected owner PID", 1, (1 << 31) - 1) for row in owners]
    if len(set(roots)) != 3:
        raise Unknown("protected manager and engines must be distinct")
    descendants = safe.descendants(roots)
    # Update the child process's own denylist before ANY owned cleanup or any
    # topology/identity refusal. The wrapper's Python globals do not cross fork/exec.
    safe.PROTECTED = tuple(sorted(set(roots) | set(descendants)))
    if set(map(str, descendants)) != set(reference["expected_descendants"]):
        raise Unknown("protected managed Abstract descendant topology changed")
    expected_roots = {row["output"]: row for row in reference["expected_roots"]}
    if set(expected_roots) != {"eDP-1", "HDMI-A-1"}:
        raise Unknown("protected output bindings changed")
    inherited = manager.protected_snapshot(path)
    result = {}
    for row in owners:
        expected = reference["expected_manager"] if row is owner else expected_roots[row["output"]]
        for key in ("pid", "starttime", "exe", "cwd", "argv", "env"):
            if row[key] != expected[key]:
                raise Unknown("saved protected managed owner binding changed")
        current = manager.trial.snapshot(row["pid"])
        if not (manager.trial.same_process(row, current) and manager.trial.same_command(row, current)):
            raise Unknown("protected managed owner lifetime/command/environment changed")
        executable = manager.trial.file_identity(Path("/proc") / str(row["pid"]) / "exe")
        if executable != expected["executable_identity"] or executable[3] != expected["exe_sha256"]:
            raise Unknown("protected managed owner executable changed")
        result[str(row["pid"])] = {
            **safe.identity(row["pid"]),
            "snapshot_sha256": digest(json.dumps(current, sort_keys=True).encode()),
            "executable_identity": executable}
        if row is not owner and result[str(row["pid"])] != inherited[str(row["pid"])]:
            raise Unknown("protected engine changed across owner census")
    for pid, identity in descendants.items():
        expected = reference["expected_descendants"][str(pid)]
        current = manager.trial.snapshot(pid)
        executable = manager.trial.file_identity(Path("/proc") / str(pid) / "exe")
        if (current != expected["snapshot"] or identity != expected["identity"]
                or executable != expected["executable_identity"] or safe.identity(pid) != identity):
            raise Unknown("protected managed descendant lifetime/command/environment changed")
        result[str(pid)] = {**identity,
                            "snapshot_sha256": digest(json.dumps(current, sort_keys=True).encode()),
                            "executable_identity": executable}
    if safe.descendants(roots) != descendants or safe.fingerprint(path) != PROTECTED_SHA256:
        raise Unknown("protected managed Abstract changed across topology census")
    return result


def require_ready_envelope():
    envelope = manager.read_json(ENVELOPE_PATH)
    reference = manager.read_json(PROTECTED_REFERENCE)
    if (envelope.get("status") != "V2_DIAGNOSTIC_READY_WITH_CURRENT_MANAGED_ABSTRACT_BINDINGS"
            or reference.get("status") != "FRESH_OPERATOR_VERIFIED_MANAGED_ABSTRACT"
            or not reference.get("expected_descendants")
            or envelope.get("binding_status") != "FINAL_SOURCE_ROLES_CPU_IMPORTS_AND_TOPOLOGY_BOUND"
            or envelope.get("native_driver") != str(Path(__file__).resolve())
            or set(envelope.get("roles", {})) != {"engine", "helper", "observer"}
            or not all(envelope["roles"].values())
            or not envelope.get("CPU_summary_sha256")
            or not envelope.get("source_manifest_sha256")
            or safe.fingerprint(PROTECTED_REFERENCE) != envelope.get("protected_Abstract_reference_sha256")):
        raise Unknown("final managed Abstract source/role/topology handoff pending; source-only packet cannot run")


def integer(value, name, minimum=0, maximum=(1 << 64) - 1):
    if type(value) is not int or not minimum <= value <= maximum:
        raise Unknown("invalid integer " + name)
    return value


def bounded(path, limit):
    fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as source:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode) or before.st_size > limit:
            raise Unknown("invalid bounded regular evidence file")
        data = source.read(limit + 1)
        after = os.fstat(source.fileno())
        if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
                after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns):
            raise Unknown("evidence changed while reading")
        if len(data) != before.st_size or len(data) > limit:
            raise Unknown("short/oversized evidence")
        return data


def decode(data):
    def pairs(items):
        result = {}
        for key, value in items:
            if key in result:
                raise Unknown("duplicate JSON field")
            result[key] = value
        return result
    try:
        return json.loads(data, object_pairs_hook=pairs,
                          parse_constant=lambda _: (_ for _ in ()).throw(Unknown("nonfinite JSON")))
    except (ValueError, UnicodeError) as error:
        raise Unknown("invalid JSON evidence") from error


def sha(value):
    if not isinstance(value, str) or re.fullmatch("[0-9a-f]{64}", value) is None:
        raise Unknown("expected lowercase SHA256")
    return value


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def route_identity(identity, sink_index, source_index):
    if not isinstance(identity, dict) or set(identity) != {
            "source", "sink", "source_output", "format_code", "rate", "channels", "channel_map"}:
        raise Unknown("incomplete RAW route identity")
    for field in ("source", "sink", "source_output", "format_code", "rate", "channels"):
        integer(identity[field], "identity." + field, 0, (1 << 32) - 1)
    if (identity["sink"] != sink_index or identity["source"] != source_index
            or identity["format_code"] != 5 or identity["rate"] != RATE
            or identity["channels"] != 2 or identity["channel_map"] != [1, 2]
            or any(type(channel) is not int for channel in identity["channel_map"])):
        raise Unknown("RAW negotiated route/format mismatch")
    return identity


def pcm16(role, frames=SOURCE_FRAMES):
    """Fixed first-party encoded data; never used to infer captured alignment."""
    left, right = SEEDS[role]
    result = bytearray()
    for _ in range(frames):
        left = (1664525 * left + 1013904223) & 0xFFFFFFFF
        right = (1664525 * right + 1013904223) & 0xFFFFFFFF
        a, b = (left >> 17) - 16384, (right >> 17) - 16384
        result.extend(struct.pack("<hh", a or 1, b or 1))
    return bytes(result)


def write_reference(path, role):
    """Explicit CPU fixture helper; caller supplies a fresh first-party location."""
    with Path(path).open("xb") as output:
        with wave.open(output, "wb") as writer:
            writer.setparams((2, 2, RATE, SOURCE_FRAMES, "NONE", "not compressed"))
            writer.writeframes(pcm16(role))


def reference(path, role, expected_hash):
    data = bounded(path, SOURCE_FRAMES * 4 + 4096)
    if digest(data) != expected_hash:
        raise Unknown("reference WAV hash mismatch")
    # wave is an independent header/parser boundary; the oracle is unpacked
    # literal PCM16, without calling the engine, FFmpeg, clock or mixer helpers.
    import io
    with wave.open(io.BytesIO(data), "rb") as source:
        if source.getparams()[:4] != (2, 2, RATE, SOURCE_FRAMES) or source.getcomptype() != "NONE":
            raise Unknown("wrong reference WAV profile")
        encoded = source.readframes(SOURCE_FRAMES + 1)
    if encoded != pcm16(role) or len(encoded) != SOURCE_FRAMES * 4:
        raise Unknown("reference WAV does not match fixed first-party role")
    if sys.byteorder != "little" or array("f").itemsize != 4:
        raise Unknown("exact f32le oracle requires four-byte little-endian float")
    return array("f", (sample[0] / 32768. for sample in struct.iter_unpack("<h", encoded))).tobytes()


def aligned_matches(data, needle, end=None):
    end = len(data) if end is None else min(len(data), end)
    result, start = [], 0
    while (found := data.find(needle, start, end)) >= 0:
        if found % FRAME_BYTES == 0:
            result.append(found // FRAME_BYTES)
        start = found + 1
    return result


def qualify_profile(a, b):
    if len(a) != SOURCE_FRAMES * FRAME_BYTES or len(b) != len(a):
        raise Unknown("wrong expanded reference length")
    marker = a[MARKER_START * FRAME_BYTES:(MARKER_START + MARKER_FRAMES) * FRAME_BYTES]
    if aligned_matches(a, marker) != [MARKER_START] or aligned_matches(b, marker):
        raise Unknown("source preamble is not unique")
    if aligned_matches(a, b[:FRAME_BYTES]):
        raise Unknown("B first stereo frame aliases A")
    for data in (a, b):
        samples = memoryview(data).cast("f")
        if any(not math.isfinite(value) or value == 0. or abs(value) > .5 for value in samples):
            raise Unknown("invalid fixed native witness sample")
        for shift in (1, 32, 64, 240, 256):
            for channel in (0, 1):
                equal = 0
                for frame in range(SOURCE_FRAMES - shift):
                    equal = equal + 1 if samples[frame * 2 + channel] == samples[(frame + shift) * 2 + channel] else 0
                    if equal >= 240:
                        raise Unknown("source has a >=240-frame alias")
    return marker


def checked_cut(cut):
    fields = {"request", "generation", "output_frame", "epoch", "origin", "ordinal"}
    if not isinstance(cut, dict) or set(cut) != fields:
        raise Unknown("incomplete accepted-cut receipt")
    for field in fields:
        integer(cut[field], "cut." + field)
    for field in ("request", "generation", "epoch", "ordinal"):
        integer(cut[field], "cut." + field, 1)
    return cut


def initial_cut(cut, request):
    checked_cut(cut)
    integer(request, "initial request", 1)
    if (cut["request"] != request or cut["epoch"] != request or cut["output_frame"] != 0
            or cut["ordinal"] != 1 or cut["origin"] != 0):
        raise Unknown("A initial cut does not attest accepted frame0/ordinal1/media0")
    return cut


def cut_certificate(initial, replacement, a_worker, b_worker, controller, source_binding):
    """Existing accepted receipts, not an invented native-write/audible ACK."""
    for worker in (a_worker, b_worker):
        for field in ("pid", "request", "sequence"):
            integer(worker.get(field), "worker." + field, 1)
    integer(controller.get("pid"), "controller.pid", 1)
    integer(controller.get("starttime"), "controller.starttime", 1)
    sha(source_binding)
    if a_worker["pid"] == b_worker["pid"] or controller["pid"] in (a_worker["pid"], b_worker["pid"]):
        raise Unknown("controller/renderer lifetimes are not distinct")
    for cut in (initial, replacement):
        checked_cut(cut)
    initial_cut(initial, a_worker["request"])
    if (initial["request"] != a_worker["request"] or initial["epoch"] != initial["request"]
            or initial["generation"] == 0 or initial["output_frame"] != 0
            or initial["ordinal"] != 1 or initial["origin"] != 0
            or replacement["request"] != b_worker["request"]
            or replacement["epoch"] != replacement["request"]
            or replacement["epoch"] == initial["epoch"] or replacement["origin"] != 0
            or replacement["generation"] != initial["generation"]):
        raise Unknown("cut generation/source epoch/origin binding mismatch")
    n = integer(replacement["output_frame"], "N", N_MIN, N_MAX)
    if n % 480 or n != (replacement["ordinal"] - 1) * 480:
        raise Unknown("cut does not describe full-block accepted A then B0")
    return {"schema": 1, "profile": PROFILE, "protocol_sha256": PROTOCOL,
            "controller": controller, "source_binding": source_binding,
            "a_worker": a_worker, "b_worker": b_worker, "a_cut": initial, "b_cut": replacement,
            "N": n, "last_accepted_A_frame_derived": n - 1, "first_accepted_B_frame_derived": n,
            "interpretation": "pre-B accepted cursor, not native-write/audible time"}


def ready(rows, binding, monitor, sink_index, source_index):
    selected = {}
    previous = -1
    for row in rows:
        if not isinstance(row, dict):
            raise Unknown("RAW stdout row is not an object")
        if row.get("event") not in {"raw_ready", "raw_first_data", "raw_status"}:
            continue
        if (row.get("binding") != binding or row.get("monitor") != monitor
                or row.get("first_fault") is not None or row.get("admission_fault") is not None):
            raise Unknown("RAW arm identity/fault transition")
        elapsed = integer(row.get("elapsed_ns"), "RAW elapsed_ns", 0, int(RAW_WALL * 1e9))
        if elapsed < previous or row.get("server_record_overflow") != "UNKNOWN":
            raise Unknown("RAW stdout chronology/overflow unknown field changed")
        previous = elapsed
        for key in ("ready", "first_data", "joined"):
            if type(row.get(key)) is not bool:
                raise Unknown("invalid RAW status boolean")
        integer(row.get("stored_bytes"), "RAW stored bytes", 0, MAX_PAYLOAD)
        identity = row.get("identity")
        # Connecting/Attempt publishes no negotiated identity, before readiness.
        if row.get("event") == "raw_status" and identity is None and not selected:
            integer(row.get("generation"), "connecting generation")
            continue
        route_identity(identity, sink_index, source_index)
        if row.get("ready") is not True or row.get("joined") is not False:
            raise Unknown("RAW route lost readiness before B")
        integer(row.get("generation"), "RAW generation", 1)
        if selected and (row["generation"], identity) != (selected["generation"], selected["identity"]):
            raise Unknown("RAW generation/route changed")
        if row.get("event") in {"raw_ready", "raw_first_data"}:
            if elapsed > int(ARM_ACK * 1e9):
                raise Unknown("RAW helper ACK exceeded fixed500ms launch arm budget")
            if row.get("ready") is not True:
                raise Unknown("RAW readiness not acknowledged")
            if row["event"] in selected or (row["event"] == "raw_first_data" and "raw_ready" not in selected):
                raise Unknown("duplicate/out-of-order RAW ACK")
            selected.update(generation=row["generation"], identity=identity)
            selected[row["event"]] = row
        if row.get("event") == "raw_first_data" and row.get("first_data") is not True:
            raise Unknown("RAW first-data ACK lacks data")
        if row.get("event") == "raw_first_data" and (row["stored_bytes"] < FRAME_BYTES or row["stored_bytes"] % FRAME_BYTES):
            raise Unknown("RAW first-data ACK has no complete stored frame")
    return selected if {"raw_ready", "raw_first_data"} <= selected.keys() else None


def load_capture(directory, binding, armed, expected_hashes=None):
    payload = bounded(directory / "capture.f32le", MAX_PAYLOAD)
    metadata = bounded(directory / "capture.events.jsonl", MAX_METADATA)
    receipt_bytes = bounded(directory / "capture.receipt.json", 16 << 10)
    hashes = {"payload_sha256": digest(payload), "metadata_sha256": digest(metadata),
              "receipt_sha256": digest(receipt_bytes)}
    if expected_hashes is not None and expected_hashes != hashes:
        raise Unknown("RAW pinned evidence hash mismatch")
    receipt = decode(receipt_bytes)
    rows = [decode(line) for line in metadata.splitlines()]
    if not isinstance(receipt, dict) or any(not isinstance(row, dict) for row in rows):
        raise Unknown("RAW record is not an object")
    if (not metadata.endswith(b"\n") or len(rows) < 2 or len(rows) > MAX_EVENTS + 2
            or len(payload) % FRAME_BYTES or len(payload) > MAX_PAYLOAD):
        raise Unknown("bad RAW length/events")
    header, footer = rows[0], rows[-1]
    if header.get("event") != "header" or footer.get("event") != "footer":
        raise Unknown("RAW header/footer absent")
    for row in (header, footer):
        if (row.get("binding") != binding or row.get("format") != "f32le"
                or row.get("rate") != RATE or row.get("channels") != 2
                or row.get("max_frames") != MAX_FRAMES or row.get("max_events") != MAX_EVENTS
                or row.get("server_record_overflow") != "UNKNOWN"):
            raise Unknown("RAW envelope identity mismatch")
        for key in ("rate", "channels", "max_frames", "max_events", "generation_final", "stored_bytes", "events"):
            integer(row.get(key), "RAW envelope." + key)
    for key in ("declared_wall_ns", "generation", "observed_bytes", "stored_bytes", "stored_frames",
                "written_payload_bytes", "written_event_bytes", "events"):
        integer(receipt.get(key), "RAW receipt." + key)
    for key in ("first_ready_ns", "first_data_ns", "capture_stopped_ns"):
        integer(receipt.get(key), "RAW receipt." + key, 0, int(RAW_WALL * 1e9))
    integer(footer.get("stored_frames"), "RAW footer stored frames")
    if receipt.get("observed_frames") is not None:
        integer(receipt["observed_frames"], "RAW observed frames")
    if type(receipt.get("observer_failed")) is not bool:
        raise Unknown("invalid observer_failed boolean")
    if (receipt.get("schema") != "monitor-raw-postjoin-v1" or receipt.get("binding") != binding
            or receipt.get("joined") is not True or receipt.get("stopped") is not True
            or receipt.get("counts_match") is not True or receipt.get("write_failed") is not False
            or footer.get("joined") is not True
            or receipt.get("finalized") is not False
            or receipt.get("acquisition") != "PENDING_OPERATOR_FINALIZATION"
            or receipt.get("continuity") != "NOT_EVALUATED"
            or receipt.get("server_record_overflow") != "UNKNOWN"
            or receipt.get("payload_sha256") is not None or receipt.get("metadata_sha256") is not None
            or receipt.get("declared_wall_ns") != int(RAW_SECONDS * 1e9)
            or receipt.get("stored_bytes") != len(payload)
            or receipt.get("written_payload_bytes") != len(payload)
            or receipt.get("written_event_bytes") != len(metadata)
            or receipt.get("stored_frames") != len(payload) // FRAME_BYTES
            or receipt.get("events") != len(rows) - 2
            or header.get("stored_bytes") != len(payload) or footer.get("stored_bytes") != len(payload)
            or header.get("events") != len(rows) - 2 or footer.get("events") != len(rows) - 2):
        raise Unknown("RAW postjoin persistence/count mismatch")
    faults = []
    if receipt["observer_failed"]:
        faults.append("observer_failed")
    for key in ("first_fault", "admission_fault"):
        if receipt.get(key) is not None or footer.get(key) is not None:
            faults.append(key)
    if (receipt.get("generation") != armed["generation"]
            or header.get("generation_final") != armed["generation"]
            or footer.get("generation_final") != armed["generation"]):
        faults.append("generation_final")
    cursor, previous_time, prefix, broken = 0, 0, 0, False
    data_chunks = 0
    observed_bytes = 0
    saw_ready, saw_stopped = False, False
    for index, row in enumerate(rows[1:-1]):
        at = integer(row.get("observed_ns"), "RAW observation", 0, int(RAW_WALL * 1e9))
        integer(row.get("ordinal"), "RAW ordinal")
        integer(row.get("generation"), "RAW generation", 1)
        integer(row.get("chunk_ordinal"), "RAW chunk ordinal")
        if row.get("ordinal") != index or at < previous_time:
            raise Unknown("RAW event ordering invalid")
        previous_time = at
        event = row.get("event")
        if saw_stopped:
            raise Unknown("RAW events after Stopped")
        if event == "Attempt" and index != 0:
            faults.append("repeated Attempt")
            broken = True
        if index == 0 and event != "Attempt":
            raise Unknown("RAW initial Attempt absent")
        if event == "Ready":
            try:
                route_identity(row.get("identity"), armed["identity"]["sink"], armed["identity"]["source"])
            except Unknown:
                faults.append("Ready identity/format")
                broken = True
            if saw_ready or index != 1 or row.get("identity") != armed["identity"]:
                faults.append("Ready ordering/identity")
                broken = True
            saw_ready = True
        if event == "Stopped":
            saw_stopped = True
        if event not in {"Attempt", "Ready", "Data", "Stopped"}:
            faults.append(str(event))
            broken = True
        if row.get("generation") != armed["generation"]:
            faults.append("event generation")
            broken = True
        if event == "Data":
            size = integer(row.get("observed_bytes"), "RAW bytes", 1, 3840)
            frames = row.get("frames")
            integer(row.get("first_capture_frame"), "RAW first capture frame")
            try:
                route_identity(row.get("identity"), armed["identity"]["sink"], armed["identity"]["source"])
            except Unknown:
                faults.append("Data identity/format")
                broken = True
            raw_range = row.get("raw_range")
            if not isinstance(raw_range, list) or len(raw_range) != 2:
                raise Unknown("invalid RAW data range")
            for value in raw_range:
                integer(value, "RAW data range integer")
            if (not saw_ready or type(frames) is not int or frames <= 0 or size != frames * FRAME_BYTES
                    or row.get("chunk_ordinal") != data_chunks or row.get("first_capture_frame") != cursor // FRAME_BYTES
                    or row.get("raw_range") != [cursor, size]
                    or row.get("identity") != armed["identity"] or cursor + size > len(payload)):
                faults.append("data ordering/range/identity")
                broken = True
            chunk = payload[cursor:cursor + size]
            if any(not math.isfinite(value[0]) for value in struct.iter_unpack("<f", chunk)):
                faults.append("nonfinite")
                broken = True
            if not broken:
                prefix = cursor + size
            cursor += size
            data_chunks += 1
            observed_bytes += size
        elif event == "Hole":
            observed_bytes += integer(row.get("observed_bytes"), "hole bytes")
        elif (integer(row.get("observed_bytes"), "nondata bytes") != 0
              or row.get("raw_range") is not None):
            raise Unknown("nondata record claimed payload bytes")
    if cursor != len(payload):
        raise Unknown("RAW payload not accounted by Data records")
    if not saw_ready or not saw_stopped or footer.get("stored_frames") != len(payload) // FRAME_BYTES:
        raise Unknown("RAW Ready/Stopped/frame count missing")
    if receipt["observed_bytes"] < observed_bytes:
        raise Unknown("RAW observed byte count is impossible")
    if not faults and (receipt["observed_bytes"] != len(payload)
                       or type(receipt.get("observed_frames")) is not int
                       or receipt["observed_frames"] != len(payload) // FRAME_BYTES):
        raise Unknown("intact RAW observed/stored counters disagree")
    return payload, sorted(set(faults)), prefix // FRAME_BYTES, {**hashes,
        "server_record_overflow": "UNKNOWN", "local_data_prefix_frames": prefix // FRAME_BYTES,
        "actual_frames": len(payload) // FRAME_BYTES, "actual_events": len(rows) - 2}


def compare_capture(payload, a, b, n, valid_prefix_frames=None, faults=()):
    integer(n, "N", N_MIN, N_MAX)
    if n % 480:
        raise Unknown("non-block N")
    if len(payload) % FRAME_BYTES or len(payload) > MAX_PAYLOAD:
        raise Unknown("unaligned/oversized capture")
    if len(a) != SOURCE_FRAMES * FRAME_BYTES or len(b) != len(a):
        raise Unknown("reference length mismatch")
    m = len(payload) // FRAME_BYTES
    prefix = m if valid_prefix_frames is None else integer(valid_prefix_frames, "valid prefix", 0, m)
    faults = list(faults)
    for index, sample in enumerate(struct.iter_unpack("<f", payload[:prefix * FRAME_BYTES])):
        if not math.isfinite(sample[0]):
            prefix = index // 2
            faults.append("nonfinite")
            break
    marker = a[MARKER_START * FRAME_BYTES:(MARKER_START + MARKER_FRAMES) * FRAME_BYTES]
    matches = aligned_matches(payload[:prefix * FRAME_BYTES], marker, SEARCH_END * FRAME_BYTES)
    result = {"status": "UNKNOWN", "verdict": "UNKNOWN", "N": n, "capture_frames": m, "faults": list(faults),
              "server_record_overflow": "UNKNOWN", "physical_av": "NOT_MEASURED", "speaker": "NOT_MEASURED"}
    if prefix < SEARCH_END:
        return {**result, "reason": "whole predeclared A preamble search window not intact"}
    if len(matches) != 1:
        return {**result, "reason": "missing/ambiguous exact A preamble"}
    c = matches[0]
    offset = c - MARKER_START
    qstart, qend = QUAL_START + offset, QUAL_END + offset
    if qstart < 0 or qend > prefix or payload[qstart * FRAME_BYTES:qend * FRAME_BYTES] != a[QUAL_START * FRAME_BYTES:QUAL_END * FRAME_BYTES]:
        return {**result, "reason": "pre-cut independent qualification incomplete/mismatched"}
    end = n + TAIL + offset
    expected = a[QUAL_START * FRAME_BYTES:n * FRAME_BYTES] + b[:TAIL * FRAME_BYTES]
    available = max(0, min(end, prefix) - qstart) * FRAME_BYTES
    observed = payload[qstart * FRAME_BYTES:qstart * FRAME_BYTES + available]
    wanted = expected[:available]
    result.update(preamble_capture_frame=c, offset=offset, qualification="EXACT",
                  scored_output_start=QUAL_START, scored_output_end=n + TAIL,
                  scored_capture_start=qstart, scored_capture_end=end)
    if observed != wanted:
        first = next(index for index, (left, right) in enumerate(zip(observed, wanted)) if left != right)
        return {**result, "status": "REFERENCE_MISMATCH", "verdict": "FAIL", "first_mismatch_output_frame": QUAL_START + first // FRAME_BYTES,
                "reason": "qualified validated prefix mismatch; no gain/time/origin fit"}
    if faults or end > prefix or end > m:
        return {**result, "reason": "whole fixed span/tail acquisition incomplete"}
    return {**result, "status": "REFERENCE_MATCH_IN_QUALIFIED_CAPTURE", "verdict": "MATCH", "expected_sha256": digest(expected),
            "observed_sha256": digest(observed), "reason": "exact bytes in declared captured interval only"}


def artifact_path(value, fresh=False):
    path = Path(value)
    if not path.is_absolute() or path != path.resolve():
        raise Unknown("artifact path must be absolute/canonical")
    if not path.is_relative_to(safe.ROOT / "artifacts") or path == safe.ROOT / "artifacts":
        raise Unknown("first-party output must be beneath artifacts")
    if fresh and path.exists():
        raise Unknown("first-party output must be fresh")
    return path


def hashed_input(value, cap):
    if not isinstance(value, dict) or set(value) != {"path", "sha256"}:
        raise Unknown("input requires exact path/hash")
    path = manager.absolute(value["path"])
    data = bounded(path, cap)
    if digest(data) != sha(value["sha256"]):
        raise Unknown("input file hash mismatch")
    return path, data


def validate_scene(root, files):
    """Deliberately narrow first-party witness, with real authored image material."""
    if not isinstance(files, dict) or not 6 <= len(files) <= 32:
        raise Unknown("scene manifest file bounds")
    actual = {}
    visited = 0
    for path in root.rglob("*"):
        visited += 1
        if visited > 64:
            raise Unknown("first-party scene tree exceeds fixed profile bounds")
        if path.is_symlink():
            raise Unknown("first-party scene contains symlink")
        if path.is_file():
            actual[str(path.relative_to(root))] = digest(bounded(path, 8 << 20))
    if actual != files:
        raise Unknown("scene manifest is incomplete or file hashes differ")
    for name, value in files.items():
        if not isinstance(name, str) or Path(name).is_absolute() or ".." in Path(name).parts:
            raise Unknown("unsafe manifest path")
        sha(value)
    project = decode(bounded(root / "project.json", 65536))
    if (set(project) - {"type", "file", "title"} or project.get("type") != "scene"
            or project.get("file") != "scene.json"):
        raise Unknown("first-party scene requires literal scene.json")
    scene = decode(bounded(root / "scene.json", 65536))
    if set(scene) != {"general", "objects"} or not isinstance(scene["objects"], list) or len(scene["objects"]) != 2:
        raise Unknown("witness requires one image and one sound, no scripts/effects")
    general = scene["general"]
    if not isinstance(general, dict) or set(general) != {"orthogonalprojection", "clearcolor"}:
        raise Unknown("witness general settings must be static projection/clearcolor")
    projection = general["orthogonalprojection"]
    if not isinstance(projection, dict) or set(projection) != {"width", "height"}:
        raise Unknown("literal witness projection required")
    for key in ("width", "height"):
        integer(projection[key], "projection." + key, 1, 4096)
    def vector(value, count, low, high):
        if not isinstance(value, str) or len(value) > 128:
            raise Unknown("literal bounded scene vector required")
        try:
            parts = [float(part) for part in value.split()]
        except ValueError as error:
            raise Unknown("invalid scene vector") from error
        if len(parts) != count or any(not math.isfinite(part) or not low <= part <= high for part in parts):
            raise Unknown("scene vector outside fixed profile")
    vector(general["clearcolor"], 3, 0., 1.)
    images = [obj for obj in scene["objects"] if isinstance(obj, dict) and "image" in obj]
    sounds = [obj for obj in scene["objects"] if isinstance(obj, dict) and "sound" in obj]
    if len(images) != 1 or len(sounds) != 1:
        raise Unknown("first-party witness must have real image + single sound")
    image, sound = images[0], sounds[0]
    if (set(image) != {"id", "image", "origin", "size"}
            or set(sound) != {"id", "sound", "playbackmode", "volume", "startsilent"}
            or sound["sound"] != ["reference.wav"] or sound["playbackmode"] != "single"
            or type(sound["volume"]) not in (int, float) or sound["volume"] != 1
            or sound["startsilent"] is not False):
        raise Unknown("witness requires static unity single-shot autoplay")
    integer(image["id"], "image id", 1)
    integer(sound["id"], "sound id", 1)
    vector(image["origin"], 3, -4096., 4096.)
    vector(image["size"], 2, 1., 4096.)
    if image["id"] == sound["id"]:
        raise Unknown("duplicate scene object id")
    # Every dereference is an exact manifest member; no fallback to user assets.
    def descriptor(name):
        if not isinstance(name, str) or name not in files:
            raise Unknown("visual reference is not a manifest member")
        return decode(bounded(root / name, 65536))
    model = descriptor(image["image"])
    if set(model) != {"material"}:
        raise Unknown("witness image model must be literal material")
    material = descriptor(model["material"])
    if set(material) != {"passes"} or len(material["passes"]) != 1:
        raise Unknown("witness material must be one authored pass")
    visual = []
    for entry in material["passes"]:
        if (set(entry) != {"shader", "blending", "textures"} or entry["blending"] != "normal"
                or not isinstance(entry["textures"], list) or len(entry["textures"]) != 1):
            raise Unknown("witness visual pass must be static and textured")
        for extension in ("vert", "frag"):
            name = "shaders/" + entry["shader"] + "." + extension
            if name not in files:
                raise Unknown("witness shader missing from manifest")
        texture = "materials/" + entry["textures"][0] + ".tex"
        if texture not in files or len(bounded(root / texture, 8 << 20)) < 64:
            raise Unknown("witness image texture missing/empty")
        visual.append(files[texture])
    return visual


def inputs(path):
    raw = bounded(path, manager.MAX_JSON)
    value = decode(raw)
    fields = {"version", "manager_inputs", "peer_scene", "observer", "source_manifest", "references", "profile"}
    if (not isinstance(value, dict) or set(value) != fields or type(value["version"]) is not int
            or value["version"] != 2 or value["profile"] != PROFILE):
        raise Unknown("invalid v2 input schema/profile")
    manager_path, manager_bytes = hashed_input(value["manager_inputs"], manager.MAX_JSON)
    manager_value = decode(manager_bytes)
    if type(manager_value.get("version")) is not int or manager_value["version"] != 1:
        raise Unknown("invalid manager input version")
    data = manager.inputs(manager_path)
    if safe.fingerprint(manager_path) != digest(manager_bytes):
        raise Unknown("manager inputs changed during validation")
    if data["protected_state"] != PROTECTED_STATE or safe.fingerprint(PROTECTED_STATE) != PROTECTED_SHA256:
        raise Unknown("v2 requires the exact protected managed Abstract denylist")
    # Bind the actual inherited dependency code too: private runner and manifest
    # hashes are captured, without trusting an installed tool of the same name.
    peer = artifact_path(value["peer_scene"])
    first = artifact_path(str(data["scene_project"]))
    if peer == first or peer.is_relative_to(first) or first.is_relative_to(peer):
        raise Unknown("first-party scene roots must be disjoint")
    observer_path, observer_bytes = hashed_input(value["observer"], 256 << 20)
    if observer_bytes[:4] != b"\x7fELF":
        raise Unknown("observer is not the pinned ELF")
    manifest_path, manifest_bytes = hashed_input(value["source_manifest"], manager.MAX_JSON)
    manifest = decode(manifest_bytes)
    if (set(manifest) != {"schema", "first_party", "profile", "scenes", "sources"}
            or type(manifest["schema"]) is not int or manifest["schema"] != 1
            or manifest["first_party"] is not True or manifest["profile"] != PROFILE
            or set(manifest["scenes"]) != {"A", "B"}):
        raise Unknown("invalid first-party source manifest")
    visual = {}
    if set(value["references"]) != {"A", "B"}:
        raise Unknown("both fixed role references required")
    expanded = {}
    for role, root in (("A", first), ("B", peer)):
        entry = manifest["scenes"][role]
        if set(entry) != {"root", "files"} or entry["root"] != str(root):
            raise Unknown("scene manifest root mismatch")
        visual[role] = validate_scene(root, entry["files"])
        ref_path, _ = hashed_input(value["references"][role], SOURCE_FRAMES * 4 + 4096)
        if ref_path != root / "reference.wav":
            raise Unknown("reference must be this role's single literal source")
        expanded[role] = reference(ref_path, role, value["references"][role]["sha256"])
    if visual["A"] == visual["B"]:
        raise Unknown("witness roles must have distinct authored images")
    if not isinstance(manifest["sources"], list) or not 2 <= len(manifest["sources"]) <= 64:
        raise Unknown("pin actual producer/helper source files")
    source_paths = set()
    for entry in manifest["sources"]:
        source, _ = hashed_input(entry, 8 << 20)
        if source in source_paths:
            raise Unknown("duplicate pinned source")
        source_paths.add(source)
    qualify_profile(expanded["A"], expanded["B"])
    binding = {"inputs_sha256": digest(raw), "manager_inputs_sha256": digest(manager_bytes),
               "source_manifest_sha256": digest(manifest_bytes), "protocol_sha256": PROTOCOL,
               "references": value["references"], "observer_sha256": value["observer"]["sha256"],
               "engine_sha256": data["engine"]["sha256"], "helper_sha256": data["helper"]["sha256"],
               "driver_sha256": safe.fingerprint(Path(__file__)),
               "supervisor_sha256": safe.fingerprint(Path(manager.__file__)),
               "safety_sha256": safe.fingerprint(Path(safe.__file__)),
               "parent_watchdog_sha256": safe.fingerprint(Path(legacy.__file__))}
    data.update(peer_scene=peer, observer={"path": observer_path, "sha256": value["observer"]["sha256"]},
                references=expanded, source_binding=digest(canonical(binding)), input_binding=binding,
                source_manifest_path=manifest_path)
    return data


def native_identity(row):
    client = row.get("client")
    # Actual pactl JSON encodes client as canonical decimal text, unlike its
    # numeric index/sink fields. Accept the same exact u32 identity in either
    # representation; never coerce bool, signs, whitespace, names or rounding.
    if isinstance(client, str):
        if re.fullmatch(r"0|[1-9][0-9]{0,9}", client) is None:
            raise Unknown("invalid canonical sink-input client reference")
        client = int(client)
    return {"index": integer(row.get("index"), "sink-input.index", 0, (1 << 32) - 1),
            "client": integer(client, "sink-input.client", 0, (1 << 32) - 1),
            "sink": integer(row.get("sink"), "sink-input.sink", 0, (1 << 32) - 1)}


def native_format(row, *, allow_corked=False):
    if (row.get("sample_specification") != "float32le 2ch 48000Hz"
            or row.get("channel_map") != "front-left,front-right"
            or row.get("mute") is not False
            or (row.get("corked") is not False and not (allow_corked and row.get("corked") is True))):
        raise Unknown("native stream must be uncorked/unmuted f32le/48000/stereo")
    volume = row.get("volume")
    if not isinstance(volume, dict) or set(volume) != {"front-left", "front-right"}:
        raise Unknown("native stream volume/channel census missing")
    if any(type(channel.get("value")) is not int or channel["value"] != 65536
           for channel in volume.values()):
        raise Unknown("native stream must retain exact unity channel gains")
    native_identity(row)


def census_input_evidence(streams, sink_index, controller_pid, renderer_pids):
    """Bounded raw field/type evidence; never routing or ownership authority."""
    def scalar(value):
        if value is None or type(value) is bool:
            return value
        if type(value) is int and -(1 << 63) <= value < (1 << 64):
            return value
        if isinstance(value, str) and len(value) <= 64 and len(canonical(value)) <= 80:
            return value
        return {"json_type": type(value).__name__, "value_not_exported": True}

    pids = {str(controller_pid), *(str(pid) for pid in renderer_pids)}
    result = {"private_sink_index": sink_index, "controller_pid": controller_pid,
              "related_streams": [], "overflow": False}
    for row in streams:
        properties = row.get("properties", {})
        if (str(properties.get("application.process.id", "")) not in pids
                and row.get("sink") != sink_index):
            continue
        if len(result["related_streams"]) == 8:
            result["overflow"] = True
            break
        fields = {key: scalar(row.get(key)) for key in (
            "index", "client", "sink", "sample_specification", "channel_map", "mute", "corked")}
        fields["properties"] = {key: scalar(properties.get(key)) for key in (
            "application.process.id", "wallarium.group")}
        result["related_streams"].append(fields)
    if len(canonical(result)) > 8192:
        return {"private_sink_index": sink_index, "controller_pid": controller_pid,
                "evidence": "NOT_EXPORTED_LIMIT", "overflow": True}
    return result


def module_identity(sinks, modules, name, expected):
    """Same exact fresh-owner pattern, with the v2 f32 sink profile pinned."""
    owned = [row for row in sinks if row.get("name") == name]
    needle = "sink_name=" + name
    candidates = []
    for row in modules:
        argument = row.get("argument") or ""
        if not isinstance(argument, str):
            raise Unknown("invalid module arguments")
        if needle in argument:
            candidates.append((row, argument))
    if not owned:
        if candidates:
            raise Unknown("owned module mention without owned sink; refuse unload")
        return None
    if len(owned) != 1 or len(candidates) != 1:
        raise Unknown("ambiguous own sink/module; refuse unload")
    owner = integer(owned[0].get("owner_module"), "null sink owner", 0, (1 << 32) - 1)
    row, argument = candidates[0]
    # Some pactl versions omit module index entirely. A present index must bind
    # independently to the numeric sink owner; absence uses the established
    # unique canonical module-argument witness, never a guessed/list ordinal.
    if "index" in row and integer(row["index"], "module index", 0, (1 << 32) - 1) != owner:
        raise Unknown("module index conflicts with sink numeric owner")
    if (owner != expected or row.get("name") != "module-null-sink" or "\n" in argument or "\r" in argument
            or argument.split() != [needle, "format=float32le", "rate=48000", "channels=2"]):
        raise Unknown("owned f32 module identity differs from saved load ID/canonical arguments")
    return owner


def private_endpoints(sinks, sources, modules, name, expected_module):
    """Bind both route directions and numeric owners before any child/RAW starts."""
    expected_module = integer(expected_module, "loaded private module", 0, (1 << 32) - 1)
    if module_identity(sinks, modules, name, expected_module) != expected_module:
        raise Unknown("exact private module unavailable")
    owned_sinks = [row for row in sinks if row.get("name") == name]
    owned_sources = [row for row in sources if row.get("name") == name + ".monitor"]
    if len(owned_sinks) != 1 or len(owned_sources) != 1:
        raise Unknown("exact private sink/monitor census unavailable")
    sink, source = owned_sinks[0], owned_sources[0]
    sink_index = integer(sink.get("index"), "private sink index", 0, (1 << 32) - 1)
    source_index = integer(source.get("index"), "private monitor index", 0, (1 << 32) - 1)
    if (sum(row.get("index") == sink_index for row in sinks) != 1
            or sum(row.get("index") == source_index for row in sources) != 1):
        raise Unknown("ambiguous private endpoint numeric identity")
    for endpoint in (sink, source):
        owner = integer(endpoint.get("owner_module"), "private endpoint owner", 0, (1 << 32) - 1)
        if owner != expected_module:
            raise Unknown("private endpoint owner differs from loaded module")
    # pactl's observed JSON schema uses names in both monitor_source fields:
    # sink -> monitor name, source -> sink name. Numeric Pulse schemas instead
    # expose sink.monitor_source and source.monitor_of_sink. Check every present
    # witness so an otherwise valid name cannot hide a conflicting numeric link.
    forward = sink.get("monitor_source")
    if isinstance(forward, str):
        if forward != source["name"]:
            raise Unknown("private sink monitor name differs")
    elif integer(forward, "sink monitor source", 0, (1 << 32) - 1) != source_index:
        raise Unknown("private sink monitor index differs")
    if "monitor_source" not in source and "monitor_of_sink" not in source:
        raise Unknown("private monitor reverse route missing")
    if "monitor_source" in source and source["monitor_source"] != name:
        raise Unknown("private monitor reverse sink name differs")
    if "monitor_of_sink" in source:
        reverse = integer(source["monitor_of_sink"], "monitor sink", 0, (1 << 32) - 1)
        if reverse != sink_index:
            raise Unknown("private monitor reverse sink index differs")
    for endpoint in (sink, source):
        if (endpoint.get("sample_specification") != "float32le 2ch 48000Hz"
                or endpoint.get("channel_map") != "front-left,front-right" or endpoint.get("mute") is not False
                or not isinstance(endpoint.get("volume"), dict)
                or set(endpoint["volume"]) != {"front-left", "front-right"}
                or any(not isinstance(channel, dict) or type(channel.get("value")) is not int
                       or channel["value"] != 65536 for channel in endpoint["volume"].values())):
            raise Unknown("private f32 sink/monitor unity profile unavailable")
    return sink_index, source_index


def controller_census(streams, sink_index, controller_pid, renderer_pids, leases, group_token, *, allow_corked=False):
    controller = str(controller_pid)
    for row in streams:
        pid = str(row.get("properties", {}).get("application.process.id", ""))
        if pid in {str(value) for value in renderer_pids}:
            raise Unknown("renderer unexpectedly owns a native stream")
        if pid == controller and row.get("sink") != sink_index:
            raise Unknown("controller native stream escaped private sink")
    own = [row for row in streams if row.get("sink") == sink_index]
    if len(own) > 1 or any(value for pid, value in leases.items() if pid != controller):
        raise Unknown("overlapping/renderer native stream or lease")
    for row in own:
        if (str(row.get("properties", {}).get("application.process.id", "")) != controller
                or row["properties"].get("wallarium.group") != group_token
                or not leases.get(controller)):
            raise Unknown("private sink contributor lacks exact controller lease/group")
        native_format(row, allow_corked=allow_corked)
    return own


def exact_lease(record, fd, runtime, group):
    """Retain actual locked file identity; legacy helper also validates lease bytes."""
    token = legacy.lease_witness(record, fd, runtime, b"explicit\0" + group.encode())
    if token is None:
        return None
    matches = []
    directory = runtime / "wallarium-audio"
    for entry in (Path("/proc") / str(record["pid"]) / "fd").iterdir():
        try:
            target = Path(os.readlink(entry))
            if target != directory / (token[3:] + ".lock"):
                continue
            info = (entry.parent.parent / "fdinfo" / entry.name).read_text()
            if not any("ADVISORY" in line and "WRITE" in line and f" {record['pid']} " in line
                       for line in info.splitlines() if line.startswith("lock:")):
                continue
            with entry.open("rb") as source:
                meta = os.fstat(source.fileno())
                if source.read(8193) != b"explicit\0" + group.encode():
                    raise Unknown("lease payload changed")
            if manager.live(record, fd):
                matches.append({"token": token, "dev": meta.st_dev, "ino": meta.st_ino, "fd": entry.name})
        except (FileNotFoundError, ProcessLookupError):
            continue
    if len(matches) != 1:
        raise Unknown("locked controller lease identity ambiguous")
    return matches[0]


def renderer_has_lease(record, fd, runtime):
    if not manager.live(record, fd):
        return False
    directory = runtime / "wallarium-audio"
    for entry in (Path("/proc") / str(record["pid"]) / "fd").iterdir():
        try:
            target = Path(os.readlink(entry))
            if target.parent != directory or re.fullmatch(r"[0-9a-f]{16}\.lock", target.name) is None:
                continue
            info = (entry.parent.parent / "fdinfo" / entry.name).read_text()
            if any("ADVISORY" in line and "WRITE" in line and f" {record['pid']} " in line
                   for line in info.splitlines() if line.startswith("lock:")):
                return True
        except (FileNotFoundError, ProcessLookupError):
            continue
    return False


def complete_rows(path):
    data = bounded(path, MAX_METADATA)
    lines = data.split(b"\n")[:-1]
    if len(lines) > MAX_EVENTS:
        raise Unknown("observer stdout record cap")
    return [decode(line) for line in lines if line]


class PersistentProbe(manager.Probe):
    def __init__(self, *args, sink, sink_index, source_index, group, **kwargs):
        super().__init__(*args, **kwargs)
        self.sink, self.sink_index, self.source_index, self.group = sink, sink_index, source_index, group
        self.samples, self.group_token, self.lease_identity, self.stream_identity = [], None, None, None
        self.observe_enabled = False
        self.observer_child = None
        self.arm0 = None
        self.arm_live = False
        self.initial_activation_confirmed = False
        self.acquisition_pending_observed = False
        self.native_owner_qualified = False
        self.ordinary_stop_requested = False
        self.native_acquisition_fault = None
        self.last_native_check = None
        self.last_observer_route_check = None
        self.b_bookkeeping_deferred = False
        self.result.update(v2_driver_sha256=safe.fingerprint(Path(__file__)),
                           input_binding=self.data["input_binding"], profile=PROFILE,
                           native_claim="qualified monitor interval only; physical speaker/scanout/A-V not measured")

    def assignment(self, output, project):
        value = super().assignment(output, project)
        value["audio"] = {"mute": False, "volume": 100, "sink": self.sink, "group": self.group}
        return value

    def start_nested(self, runtime):
        # The inherited probe puts caches beneath its /tmp compositor runtime.
        # Scene audio correctly refuses RAM-backed snapshots. Keep compositor
        # isolation, but give this owned controller/worker tree its own cache
        # beneath the fresh artifact output. The engine still checks its actual
        # filesystem, anchors/mode/UID, byte caps and anonymous-file cleanup.
        cache = self.args.output / "audio-snapshot-cache"
        cache.mkdir(mode=0o700)
        info = cache.stat(follow_symlinks=False)
        if not stat.S_ISDIR(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o700 or info.st_uid != os.getuid():
            raise Unknown("fresh private audio snapshot cache identity/mode unavailable")
        self.result["audio_snapshot_cache"] = {
            "path": str(cache), "dev": info.st_dev, "ino": info.st_ino,
            "uid": info.st_uid, "mode": stat.S_IMODE(info.st_mode),
            "reason": "V2 owned cache outside inherited tmpfs compositor runtime; engine non-RAM guard retained"}
        super().start_nested(runtime)
        self.env["XDG_CACHE_HOME"] = str(cache)

    def request(self, *args, **kwargs):
        # The inherited socket operation already bounds each phase. Narrow its
        # aggregate deadline during RAW, so a stalled status cannot extend arm0.
        preparation_deadline = self.deadline
        if self.arm_live:
            self.deadline = min(self.deadline, self.arm0 + RAW_WALL)
        try:
            result = super().request(*args, **kwargs)
        finally:
            self.deadline = preparation_deadline
        for row in result.get("outputs", []):
            if row.get("worker") is not None:
                self.pin_reported_worker(row)
        return result

    def pin_reported_worker(self, row):
        try:
            return self.pin_worker(row)
        except (OSError, RuntimeError) as error:
            # A reported PID may already have exited before /proc/EXE pinning.
            # Preserve one actual controller status before cleanup removes state;
            # this does not revive the worker or authorize any observation.
            self.result["worker_pin_failure"] = {
                "pid": row["worker"].get("pid"), "request": row["worker"].get("request"),
                "error": f"{type(error).__name__}: {error}"}
            deadline = self.deadline
            if self.arm_live:
                self.deadline = min(deadline, self.arm0 + RAW_WALL)
            try:
                self.result["manager_status_at_worker_pin_failure"] = super().request("status")
            except BaseException as diagnostic:
                self.result["manager_status_at_worker_pin_failure_error"] = f"{type(diagnostic).__name__}: {diagnostic}"
            finally:
                self.deadline = deadline
            raise Unknown("reported worker lifetime ended/unavailable before pin; native qualification refused") from error

    def require_b_freshness(self, now=None):
        if now is None:
            now = time.monotonic()
        native, route = self.last_native_check, self.last_observer_route_check
        self.result["last_B_freshness_check"] = {"checked_at": now,
            "native_at": native.get("at") if isinstance(native, dict) else None,
            "route_at": route.get("at") if isinstance(route, dict) else None}
        if (not isinstance(native, dict) or not isinstance(route, dict)
                or native["lease"] != self.lease_identity or not native["lease"]
                or native["stream"] != self.stream_identity or not native["stream"]
                or not 0 <= now - native["at"] <= B_COMMAND_SLACK
                or not 0 <= now - route["at"] <= B_COMMAND_SLACK):
            raise Unknown("B native/observer route proof not fresh within50ms; B refused")

    def b_liveness_checkpoint(self):
        """Same validation duties as inherited tick, without rediscovery scans."""
        self.require_qualified_owner()
        if self.native_acquisition_fault is not None:
            self.capture_loss_status()
            raise Unknown(self.native_acquisition_fault + "; B preparation refused")
        self.interrupts.checkpoint()
        now = time.monotonic()
        if now >= min(self.deadline, self.arm0 + RAW_WALL):
            raise Unknown("fixed RAW/aggregate deadline expired before B")
        if select.select([self.pipe], [], [], 0)[0] and not os.read(self.pipe, 1):
            raise InterruptedError("probe supervisor disappeared")
        if not manager.live(*self.manager_pin):
            raise Unknown("controller must remain live before B")

    def b_send_checkpoint(self):
        """Local guards only; external route proofs must remain <= original50ms."""
        timing = {"began": time.monotonic()}
        self.result["last_B_local_checkpoint_timing"] = timing
        self.b_liveness_checkpoint()
        self.require_b_freshness()
        timing["initial_freshness_completed"] = time.monotonic()
        owner, fd = self.manager_pin
        timing["lease_began"] = time.monotonic()
        witness = exact_lease(owner, fd, Path(self.env["XDG_RUNTIME_DIR"]), self.group)
        timing["lease_completed"] = time.monotonic()
        if witness is None:
            self.native_acquisition_fault = "established controller stream/lease disappeared before ordinary Stop"
            self.result["native_acquisition_fault"] = self.native_acquisition_fault
            self.capture_loss_status()
            raise Unknown(self.native_acquisition_fault + "; B preparation refused")
        if witness != self.lease_identity:
            raise Unknown("controller locked lease dev/inode/fd changed")
        for renderer, renderer_fd in self.worker_pins.values():
            if renderer_has_lease(renderer, renderer_fd, Path(self.env["XDG_RUNTIME_DIR"])):
                raise Unknown("renderer holds a native audio lease")
        # Re-read all bounded RAW records/faults and actual observer liveness.
        # Only the already verified external route may be reused, with an age
        # bound equal to the old entire50ms post-target command window.
        timing["renderers_completed"] = time.monotonic()
        timing["RAW_began"] = time.monotonic()
        self.observer_checkpoint(require_arm=True, reuse_recent_route=True)
        timing["RAW_completed"] = time.monotonic()
        self.require_b_freshness()
        timing["completed"] = time.monotonic()

    def wait_b_command_point(self):
        timing = {"began": time.monotonic(), "target": self.arm0 + APPLY_AT, "iterations": 0}
        self.result["B_wait_timing"] = timing
        try:
            while time.monotonic() < self.arm0 + APPLY_AT:
                timing["iteration_began"] = time.monotonic()
                critical = timing["iteration_began"] >= self.arm0 + APPLY_AT - B_COMMAND_SLACK
                timing["service"] = "critical validation" if critical else "full tick"
                if critical:
                    # Only rediscovery is deferred in the existing final50ms.
                    # Actual native/RAW validation is not replaced by a timer.
                    self.b_bookkeeping_deferred = True
                    timing.setdefault("critical_entered", time.monotonic())
                    self.b_liveness_checkpoint()
                    self.observe_audio()
                else:
                    self.tick()
                timing["tick_completed"] = time.monotonic()
                self.observer_checkpoint(require_arm=True)
                timing["route_completed"] = time.monotonic()
                if critical:
                    self.b_liveness_checkpoint()
                    self.require_b_freshness()
                pause = min(.01, max(0., self.arm0 + APPLY_AT - time.monotonic()))
                timing["sleep_requested_seconds"] = pause
                timing["sleep_began"] = time.monotonic()
                time.sleep(pause)
                timing["sleep_completed"] = time.monotonic()
                timing["iterations"] += 1
        finally:
            timing["completed"] = time.monotonic()

    def flush_b_bookkeeping(self, *, preserve_failure):
        """Attempt all deferred discoveries before any ordinary cleanup path."""
        if not self.b_bookkeeping_deferred:
            return
        timing = {"began": time.monotonic(), "preserve_primary_failure": preserve_failure, "errors": []}
        self.result["B_bookkeeping_refresh"] = timing
        operations = (
            ("descendants", lambda: safe.remember_descendants(self.children, self.tracked)),
            ("scopes", lambda: safe.remember_scopes(self.tracked, self.scopes, self.env)),
            ("manager_descendants", lambda: self.manager_descendants.update(safe.descendants([self.manager.pid]))
                if self.manager is not None else None),
        )
        for name, operation in operations:
            try:
                operation()
            except BaseException as error:
                # A discovery failure must not skip the remaining owners or
                # replace an already established B/RAW/ownership failure.
                timing["errors"].append({"operation": name,
                    "error": f"{type(error).__name__}: {error}"[:1024]})
        timing["completed"] = time.monotonic()
        if timing["errors"]:
            if not preserve_failure:
                raise Unknown("deferred B ownership bookkeeping failed; native qualification refused")
        else:
            self.b_bookkeeping_deferred = False

    def apply_b_at_fixed_point(self):
        try:
            self.wait_b_command_point()
            reply = self.apply_b()
        except BaseException:
            self.flush_b_bookkeeping(preserve_failure=True)
            raise
        self.flush_b_bookkeeping(preserve_failure=False)
        return reply

    def apply_b(self):
        """Negotiate on the owned manager socket, then fence both mutation writes.

        Full native/observer route checks run in the existing wait loop. Their
        verified identities must remain <=50ms old at each write. Local lease,
        liveness, RAW metadata and socket peer guards still run before sending.
        Both proposal and accept retain the original arm0+4..4.05s interval.
        """
        self.require_qualified_owner()
        timing = {"entered": time.monotonic(), "command_start": self.arm0 + APPLY_AT,
                  "command_end": min(self.deadline, self.arm0 + APPLY_AT + B_COMMAND_SLACK)}
        self.result["B_command_timing"] = timing
        config = {"version": manager.DESIRED_VERSION,
                  "assignments": [self.assignment(self.output, self.data["peer_scene"])]}
        hello = canonical(manager.hello_frame("manager-audio-probe-v2")) + b"\n"
        initial = canonical(manager.request_frame("apply", self.output, config)) + b"\n"
        command_start = self.arm0 + APPLY_AT
        command_end = min(self.deadline, self.arm0 + APPLY_AT + B_COMMAND_SLACK)
        timing["local_checkpoint_began"] = time.monotonic()
        self.b_send_checkpoint()
        timing["local_checkpoint_completed"] = time.monotonic()
        record, fd = self.manager_pin

        def remaining(until=command_end):
            value = until - time.monotonic()
            if value <= 0:
                timing["deadline_refused_at"] = time.monotonic()
                raise Unknown("fixed B socket command deadline missed before send; B refused")
            return value

        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            timing["connect_began"] = time.monotonic()
            connection.settimeout(remaining())
            connection.connect(str(self.state / "manager.sock"))
            timing["connect_completed"] = time.monotonic()
            peer, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if peer != record["pid"] or uid != os.getuid() or not manager.live(record, fd):
                raise Unknown("B socket is not the exact owned controller")

            def check_write_boundary():
                connection.settimeout(remaining())
                if self.native_acquisition_fault is not None:
                    raise Unknown(self.native_acquisition_fault + "; B refused at socket send guard")
                # Nothing which can call tick, connect, inventory or event
                # collection occurs between this fence and the actual write.
                began = time.monotonic()
                if not command_start <= began < command_end:
                    raise Unknown("fixed B socket command point missed before send; B refused")
                self.require_b_freshness(began)
                return began

            def send(frame, phase):
                timing[phase + "_checkpoint_began"] = time.monotonic()
                self.b_send_checkpoint()
                timing[phase + "_checkpoint_completed"] = time.monotonic()
                began = check_write_boundary()
                timing[phase + "_write_began"] = began
                connection.sendall(frame)
                ended = time.monotonic()
                timing[phase + "_write_completed"] = ended
                self.event("fixed-arm-plus4-B-socket-send", phase=phase, arm0=self.arm0,
                           command_monotonic=began, socket_send_completed_monotonic=ended)
                if ended > command_end:
                    raise Unknown("B socket write crossed fixed command deadline; no timing qualification")

            frame = bytearray()

            def receive(until):
                while b"\n" not in frame:
                    connection.settimeout(remaining(until))
                    chunk = connection.recv(4096)
                    if not chunk:
                        raise Unknown("manager disconnected before B acceptance")
                    frame.extend(chunk)
                    if len(frame) > manager.MAX_JSON:
                        raise Unknown("B manager response exceeds byte limit")
                end = frame.index(b"\n")
                value = decode(frame[:end])
                del frame[:end + 1]
                if not isinstance(value, dict):
                    raise Unknown("B manager response is not an object")
                return value

            timing["hello_began"] = check_write_boundary()
            connection.sendall(hello)
            try:
                manager.require_hello(receive(command_end))
                timing["hello_completed"] = time.monotonic()
                send(initial, "proposal")
                reply = receive(command_end)
                send(canonical(manager.accept_frame(reply)) + b"\n", "accept")
                reply = receive(min(self.deadline, self.arm0 + RAW_WALL))
                status = manager.status_diagnostics(reply, "apply")
            except Unknown:
                raise
            except RuntimeError as error:
                raise Unknown(str(error)) from error
        self.event("apply", response=reply)
        for row in status.get("outputs", []):
            if row.get("worker") is not None:
                self.pin_reported_worker(row)
        return status

    def tick(self):
        timing = {"began": time.monotonic()}
        self.result["last_tick_timing"] = timing
        try:
            super().tick()
            timing["inherited_completed"] = time.monotonic()
            if self.arm_live and time.monotonic() >= self.arm0 + RAW_WALL:
                raise Unknown("fixed RAW arm deadline expired")
            if self.observe_enabled:
                self.observe_audio()
                timing["native_completed"] = time.monotonic()
        finally:
            timing["completed"] = time.monotonic()

    def observe_audio(self):
        timing = {"began": time.monotonic()}
        self.result["last_native_census_timing"] = timing
        record, fd = self.manager_pin
        if not manager.live(record, fd):
            raise Unknown("controller must remain live during native census")
        leases = {}
        for owner, owner_fd in [self.manager_pin, *self.worker_pins.values()]:
            if owner["pid"] != record["pid"] and renderer_has_lease(owner, owner_fd, Path(self.env["XDG_RUNTIME_DIR"])):
                raise Unknown("renderer holds a native audio lease")
            witness = exact_lease(owner, owner_fd, Path(self.env["XDG_RUNTIME_DIR"]), self.group)
            leases[str(owner["pid"])] = witness
        witness = leases[str(record["pid"])]
        if witness:
            if self.lease_identity is not None and witness != self.lease_identity:
                raise Unknown("controller locked lease dev/inode/fd changed")
            self.lease_identity = witness
            self.group_token = witness["token"]
        timing["leases_completed"] = time.monotonic()
        streams = inventory("sink-inputs", self.env)
        timing["inventory_completed"] = time.monotonic()
        observed_own = [row for row in streams if row.get("sink") == self.sink_index]
        if (self.native_owner_qualified and not self.ordinary_stop_requested
                and (not witness or len(observed_own) != 1) and self.native_acquisition_fault is None):
            self.native_acquisition_fault = "established controller stream/lease disappeared before ordinary Stop"
            self.result["native_acquisition_fault"] = self.native_acquisition_fault
        if len(self.samples) >= MAX_EVENTS:
            raise Unknown("sampled audio census cap")
        self.samples.append({"monotonic": time.monotonic(), "controller": record,
                             "leases": leases, "own_sink_streams": observed_own,
                             "native_acquisition_fault": self.native_acquisition_fault,
                             "initial_activation_confirmed": self.initial_activation_confirmed,
                             "native_owner_qualified": self.native_owner_qualified})
        renderers = [item["pid"] for item, _ in self.worker_pins.values()]
        self.result["last_native_census_input"] = census_input_evidence(
            streams, self.sink_index, record["pid"], renderers)
        try:
            own = controller_census(streams, self.sink_index, record["pid"],
                                    renderers, leases, self.group_token,
                                    allow_corked=not self.native_owner_qualified)
        except Unknown:
            self.result["native_census_failure"] = self.result["last_native_census_input"]
            raise
        if (not self.native_owner_qualified
                and (not witness or len(own) != 1 or own[0].get("corked") is not False)):
            # Either the tick census or the direct acquisition census can reset
            # stability. Neither resets the one absolute acquisition deadline.
            self.acquisition_pending_observed = True
        if own:
            identity = native_identity(own[0])
            identity["pid"] = record["pid"]
            if self.stream_identity is not None and identity != self.stream_identity:
                raise Unknown("controller native stream/client identity changed")
            self.stream_identity = identity
        timing["verified_at"] = time.monotonic()
        self.last_native_check = {"at": timing["leases_completed"], "lease": witness,
                                  "stream": self.stream_identity if own else None}
        return own, leases

    def require_qualified_owner(self):
        if (not self.initial_activation_confirmed or not self.native_owner_qualified
                or self.ordinary_stop_requested):
            raise Unknown("qualified live controller owner required before RAW/B")

    def positive_owner(self):
        if not self.initial_activation_confirmed:
            raise Unknown("authenticated ACTIVE for exact A required before native qualification")
        stable = None
        until = min(self.deadline, time.monotonic() + 5)
        while time.monotonic() < until:
            self.acquisition_pending_observed = False
            self.tick()
            own, leases = self.observe_audio()
            observed = time.monotonic()
            if observed >= until:
                break
            if (not self.acquisition_pending_observed and len(own) == 1
                    and own[0].get("corked") is False
                    and leases.get(str(self.manager_pin[0]["pid"]))):
                stable = observed if stable is None else stable
                if observed - stable >= .250:
                    self.native_owner_qualified = True
                    self.event("controller-native-stable", duration_min_seconds=.250,
                               lease=self.lease_identity, stream=self.stream_identity)
                    return
            else:
                stable = None
            time.sleep(.01)
        raise Unknown("controller unique native stream/lease not stable for250ms")

    def accepted_status(self, project):
        status = self.request("status")
        row = manager.output_row(status, self.output)
        manager.require_active(row, project)
        slot = row.get("controller_audio")
        request = row["worker"]["request"]
        integer(request, "active worker request", 1)
        if isinstance(slot, dict):
            integer(slot.get("owner_pid"), "slot owner pid", 1)
            integer(slot.get("active_request"), "slot active request", 1)
        if (not isinstance(slot, dict) or slot.get("owner_pid") != self.manager_pin[0]["pid"]
                or slot.get("active_request") != request or slot.get("failure") is not None
                or slot.get("ready") is not True or not isinstance(slot.get("cut"), dict)
                or slot["cut"].get("request") != request):
            raise Unknown("active controller audio slot/cut/request binding absent")
        return status, row, slot["cut"]

    def observer_route(self, armed):
        timing = {"began": time.monotonic()}
        self.result["last_observer_route_timing"] = timing
        identity = armed["identity"]
        route_identity(identity, self.sink_index, self.source_index)
        outputs = inventory("source-outputs", self.env)
        timing["inventory_completed"] = time.monotonic()
        matches = [row for row in outputs if row.get("index") == identity["source_output"]]
        if (len(matches) != 1 or matches[0].get("source") != self.source_index
                or str(matches[0].get("properties", {}).get("application.process.id", "")) != str(self.observer_child.pid)):
            raise Unknown("observer source-output route/PID changed")
        timing["verified_at"] = time.monotonic()
        self.last_observer_route_check = {"at": timing["began"], "identity": dict(identity)}
        return matches[0]

    def capture_loss_status(self):
        if ("status_after_native_acquisition_fault" in self.result
                or "status_after_native_acquisition_fault_error" in self.result):
            return
        original_deadline = None
        started = time.monotonic()
        try:
            original_deadline = self.deadline
            if self.arm_live:
                self.deadline = min(original_deadline, self.arm0 + RAW_WALL)
            # One exact owned controller read before ordinary cleanup destroys
            # its live actor status. This never clears the original sticky loss.
            status = super().request("status")
            self.result["status_after_native_acquisition_fault"] = {
                "started_monotonic": started, "completed_monotonic": time.monotonic(),
                "status": status}
        except BaseException as error:
            self.result["status_after_native_acquisition_fault_error"] = {
                "started_monotonic": started, "completed_monotonic": time.monotonic(),
                "error": f"{type(error).__name__}: {error}"[:1024]}
        finally:
            if original_deadline is not None:
                self.deadline = original_deadline

    def observer_checkpoint(self, require_arm=False, *, reuse_recent_route=False):
        if self.native_acquisition_fault is not None:
            self.capture_loss_status()
            raise Unknown(self.native_acquisition_fault + "; B preparation refused")
        if self.observer_child.poll() is not None or not manager.live(*self.observer_pin):
            raise Unknown("observer ended before B command")
        for name in ("monitor.jsonl", "observer.log"):
            if (self.args.output / name).stat().st_size > MAX_METADATA:
                raise Unknown("observer log cap")
        rows = complete_rows(self.args.output / "monitor.jsonl")
        armed = ready(rows, self.data["source_binding"], self.sink + ".monitor", self.sink_index, self.source_index)
        if require_arm and armed is None:
            raise Unknown("actual raw_ready + raw_first_data absent")
        if armed:
            if reuse_recent_route:
                proof = self.last_observer_route_check
                if (not isinstance(proof, dict) or proof["identity"] != armed["identity"]
                        or not 0 <= time.monotonic() - proof["at"] <= B_COMMAND_SLACK):
                    raise Unknown("B observer route proof stale/changed; B refused")
            else:
                self.observer_route(armed)
        return armed

    def start_observer(self):
        self.require_qualified_owner()
        observer = self.data["observer"]
        self.arm0 = time.monotonic()
        self.arm_live = True
        self.raw_directory = self.args.output / "raw"
        command = [str(observer["path"]), "--monitor", self.sink + ".monitor", "--duration", "7.5",
                   "--raw-output-dir", str(self.raw_directory), "--raw-binding", self.data["source_binding"]]
        with (self.args.output / "monitor.jsonl").open("xb") as output, (self.args.output / "observer.log").open("xb") as errors:
            child = subprocess.Popen(command, env=self.env, stdin=subprocess.DEVNULL, stdout=output, stderr=errors)
        self.observer_child = child
        self.children.append(child)
        safe.registry_update(children=self.children)
        record = safe.identity(child.pid)
        pinned = safe.pin_discovered(record, lambda current: current["ppid"] == os.getpid())
        if pinned is None:
            raise Unknown("new observer exact pin failed")
        fd, record = pinned
        self.observer_pin = record, fd
        self.tracked[record["pid"]] = pinned
        if safe.fingerprint(Path("/proc") / str(record["pid"]) / "exe") != observer["sha256"]:
            raise Unknown("actual observer ELF mismatch")
        self.result["observer_identity"] = record
        while time.monotonic() < self.arm0 + ARM_ACK:
            self.tick()
            armed = self.observer_checkpoint()
            if armed:
                observed = time.monotonic()
                if observed > self.arm0 + ARM_ACK:
                    break
                self.result["raw_arm"] = {"launch_monotonic": self.arm0, "ack_observed_monotonic": observed,
                                           "records": armed, "command": command}
                safe.save(self.args.output / "raw-arm.json", self.result["raw_arm"])
                return armed
            time.sleep(.002)
        raise Unknown("actual arm ACKs not both observed within500ms; B refused")

    def wait_active_until(self, project, until):
        while time.monotonic() < until:
            self.tick()
            status = self.request("status")
            row = manager.output_row(status, self.output)
            if row["stage"] == manager.ACTIVE and (row.get("confirmed") or {}).get("project") == str(project):
                return row
            time.sleep(.01)
        raise Unknown("B confirmation missed fixed arm deadline")

    def stop_b(self, second):
        old_record, old_fd = self.worker_pins[(second["worker"]["pid"], second["worker"]["request"])]
        # Explicit ordinary Stop begins the allowed retirement phase. Startup
        # and this phase permit absence; neither can clear a prior sticky loss.
        self.ordinary_stop_requested = True
        self.request("stop", self.output)
        until = min(self.deadline, time.monotonic() + 10)
        while time.monotonic() < until:
            self.tick()
            row = manager.output_row(self.request("status"), self.output)
            own, leases = self.observe_audio()
            if (row["stage"] == "stopped" and row.get("worker") is None and row.get("enabled") is False
                    and row.get("controller_audio") is None and select.select([old_fd], [], [], 0)[0]
                    and not own and not any(leases.values()) and manager.live(*self.manager_pin)):
                self.event("B-exited-slot-stream-lease-absent-controller-alive", worker=old_record, status=row)
                return
            time.sleep(.02)
        raise Unknown("ordinary Stop did not prove B exit/slot/lease/stream absence with live controller")

    def exercise(self):
        self.observe_enabled = True
        self.apply(self.output, self.data["scene_project"])
        first = self.wait(self.output, lambda row: row["stage"] == manager.ACTIVE, 10)
        manager.require_active(first, self.data["scene_project"])
        # The authenticated matching ACTIVE status follows manager commit and
        # permit-audio. Earlier Ready/Initial status grants no live authority.
        self.initial_activation_confirmed = True
        self.positive_owner()
        self.capture("audio-v2-scene-a", first)
        a_status, first, a_cut = self.accepted_status(self.data["scene_project"])
        initial_cut(a_cut, first["worker"]["request"])
        old_record, old_fd = self.worker_pins[(first["worker"]["pid"], first["worker"]["request"])]
        armed = self.start_observer()
        # Defer only final-window rediscovery; restore it after the handshake
        # or on any failure before the inherited cleanup path is entered.
        self.apply_b_at_fixed_point()
        second = self.wait_active_until(self.data["peer_scene"], self.arm0 + RAW_WALL)
        if not select.select([old_fd], [], [], 0)[0]:
            raise Unknown("B confirmed before A actual pidfd exit")
        b_status, second, b_cut = self.accepted_status(self.data["peer_scene"])
        certificate = cut_certificate(a_cut, b_cut, first["worker"], second["worker"],
                                      self.manager_pin[0], self.data["source_binding"])
        certificate.update(a_status=a_status, b_status=b_status, a_identity=old_record,
                           b_identity=self.worker_pins[(second["worker"]["pid"], second["worker"]["request"])][0],
                           input_binding=self.data["input_binding"], lease=self.lease_identity,
                           stream=self.stream_identity, latched_monotonic=time.monotonic())
        # Latch/hash N before even opening capture.f32le. No postcut alignment fit.
        certificate_bytes = canonical(certificate)
        with (self.args.output / "cut-certificate.json").open("xb") as output:
            output.write(certificate_bytes)
            output.flush()
            os.fsync(output.fileno())
        self.result["cut_certificate_sha256"] = digest(certificate_bytes)
        self.result["N"] = certificate["N"]
        try:
            while self.observer_child.poll() is None and time.monotonic() < self.arm0 + RAW_WALL:
                self.tick()
                time.sleep(.01)
            # Separate bounded cleanup cannot grant more captured duration.
            self.arm_live = False
            if self.observer_child.poll() is None:
                signal.pidfd_send_signal(self.observer_pin[1], signal.SIGTERM)
                try:
                    self.observer_child.wait(timeout=RAW_CLEANUP)
                except subprocess.TimeoutExpired as error:
                    raise Unknown("observer cleanup3s exceeded; supervisor must retire exact owner") from error
                raise Unknown("observer exceeded fixed10s arm wall; no extension")
            rc = self.observer_child.wait(timeout=0)
            if digest(bounded(self.args.output / "cut-certificate.json", manager.MAX_JSON)) != self.result["cut_certificate_sha256"]:
                raise Unknown("latched accepted-cut certificate hash changed before RAW read")
            payload, faults, prefix, hashes = load_capture(self.raw_directory, self.data["source_binding"], armed)
            if rc != 0:
                faults.append("observer exit nonzero")
            if self.native_acquisition_fault is not None:
                faults.append(self.native_acquisition_fault)
            analysis = compare_capture(payload, self.data["references"]["A"], self.data["references"]["B"],
                                       certificate["N"], prefix, faults)
            self.result["audio_analysis"] = analysis
            self.arm_live = False
            try:
                self.capture("audio-v2-scene-b-after-observation", second)
            finally:
                # Capture/status checks still census the established owner.
                # Include any post-tail loss before finalizing, even if the
                # exact same lease/stream subsequently reappeared.
                if self.native_acquisition_fault is not None and self.native_acquisition_fault not in faults:
                    faults.append(self.native_acquisition_fault)
                    analysis = compare_capture(payload, self.data["references"]["A"], self.data["references"]["B"],
                                               certificate["N"], prefix, faults)
                finalized = {"schema": "managed-audio-v2-operator-v1", "finalized": rc == 0 and not faults,
                             "observer_exit_code": rc, "joined_process": True, "binding": self.data["source_binding"],
                             "cut_certificate_sha256": self.result["cut_certificate_sha256"], **hashes,
                             "faults": faults, "analysis": analysis, "server_record_overflow": "UNKNOWN"}
                safe.save(self.args.output / "operator-receipt.json", finalized)
                safe.save(self.args.output / "analysis.json", analysis)
                self.result["audio_analysis"] = analysis
        finally:
            self.arm_live = False
            self.stop_b(second)
        if analysis["status"] != "REFERENCE_MATCH_IN_QUALIFIED_CAPTURE":
            raise Unknown("continuity result " + analysis["status"] + ": " + analysis["reason"])
        self.observe_enabled = False

    def run(self):
        try:
            return super().run()
        finally:
            safe.save(self.args.output / "audio-census.json", self.samples)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--run", action="store_true", help="ENV-only native appointment; default is read-only")
    parser.add_argument("--write-reference", type=Path, help="CPU-only NEW first-party artifact WAV")
    parser.add_argument("--role", choices=("A", "B"))
    parser.add_argument("--protected-state", type=Path, help="managed state snapshot to protect")
    parser.add_argument("--protected-sha256", help="expected SHA-256 of --protected-state")
    parser.add_argument("--protected-reference", type=Path,
                        help="operator reference binding the protected state; envelope.json is two levels up")
    args = parser.parse_args()
    protected = (args.protected_state, args.protected_sha256, args.protected_reference)
    if args.write_reference is None:
        if any(value is None for value in protected):
            parser.error("--protected-state, --protected-sha256 and --protected-reference required")
        bind_protected(args.protected_state, args.protected_sha256, args.protected_reference)
    if args.run:
        require_ready_envelope()
    if args.write_reference is not None:
        if args.inputs is not None or args.output is not None or args.run or args.role is None:
            parser.error("reference mode takes only --write-reference and --role")
        path = artifact_path(str(args.write_reference), fresh=True)
        if path.name != "reference.wav" or not path.parent.is_dir():
            parser.error("explicit fresh first-party reference.wav parent must already exist")
        write_reference(path, args.role)
        print(json.dumps({"role": args.role, "sha256": safe.fingerprint(path), "profile": PROFILE}))
        return 0
    if args.inputs is None or args.output is None or args.role is not None:
        parser.error("--inputs and --output required")
    data = inputs(manager.absolute(str(args.inputs)))
    artifact_path(str(args.output), fresh=True)
    if not args.run:
        print("DRY RUN: exact v2 inputs/reference profile checked; no native operations launched")
        return 0
    if not all(os.environ.get(key) for key in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY")):
        parser.error("explicit graphical/audio environment required")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("Linux pidfd APIs required")
    parent_interrupts = manager.Interrupts()
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, parent_interrupts.handle)
    os.umask(0o077)
    args.output.mkdir(mode=0o700)
    sink = f"wlr_audio_test_manager_v2_{os.getpid()}_{time.monotonic_ns()}"
    group = f"manager-handoff-v2-{os.getpid()}-{time.monotonic_ns()}"
    env = dict(os.environ)
    before = defaults(env)
    volume_before = {kind: inventory(kind, env) for kind in ("sinks", "sources")}
    protected_before = managed_protected_snapshot(data["protected_state"])
    module, status = None, 1
    report = {"status": "FAIL", "sink": sink, "group": group, "defaults_before": before,
              "protected_before": protected_before, "input_binding": data["input_binding"]}
    try:
        parent_interrupts.checkpoint()
        if module_identity(inventory("sinks", env), inventory("modules", env), sink, None) is not None:
            raise Unknown("unique owned sink already exists")
        loaded = subprocess.check_output(["pactl", "load-module", "module-null-sink", "sink_name=" + sink,
                                          "format=float32le", "rate=48000", "channels=2"], env=env, timeout=3, text=True).strip()
        if not loaded.isdecimal():
            raise Unknown("invalid own module ID")
        module = int(loaded)
        sink_index, source_index = private_endpoints(
            inventory("sinks", env), inventory("sources", env), inventory("modules", env), sink, module)
        roots = [int(pid) for pid in protected_before]
        safe.PROTECTED = tuple(set(roots) | set(safe.descendants(roots)))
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
            os._exit(PersistentProbe(args, data, read_fd, interrupts, sink=sink,
                                    sink_index=sink_index, source_index=source_index, group=group).run())
        os.close(read_fd)
        status = legacy.wait_parent(pid, safe.identity(pid), write_fd, manager.RUN_SECONDS, safe.REGISTRY, parent_interrupts)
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
                raise Unknown("exact owned sink remained after cleanup")
            report["defaults_after"] = defaults(env)
            if report["defaults_after"] != before:
                raise Unknown("default devices changed")
            def volumes(rows):
                return {row["name"]: {key: row.get(key) for key in ("index", "mute", "volume", "base_volume")}
                        for row in rows if row.get("name") not in (sink, sink + ".monitor")}
            for kind in ("sinks", "sources"):
                if volumes(volume_before[kind]) != volumes(inventory(kind, env)):
                    raise Unknown("existing device volume/mute/identity census changed")
            report["protected_after"] = managed_protected_snapshot(data["protected_state"])
            if report["protected_after"] != protected_before:
                raise Unknown("protected managed Abstract identity changed")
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
