"""CPU-only exact witness controls. No compositor/audio/native child is launched."""
import copy
import contextlib
import io
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest import mock
import wave

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import manager_audio_probe_v2 as probe


def expanded(role):
    states = list({"A": (0x13579BDF, 0x2468ACE1), "B": (0xA5A55A5A, 0x5A5AA5A5)}[role])
    result = bytearray()
    for _ in range(768000):
        for channel in (0, 1):
            states[channel] = (states[channel] * 1664525 + 1013904223) % (2 ** 32)
            value = (states[channel] >> 17) - 16384
            result.extend(struct.pack("<f", (value if value else 1) / 32768.))
    return bytes(result)


def identity():
    return {"source": 7, "sink": 8, "source_output": 9, "format_code": 5,
            "rate": 48000, "channels": 2, "channel_map": [1, 2]}


def arm_rows():
    base = {"binding": "b" * 64, "monitor": "wlr_audio_test_v2.monitor", "elapsed_ns": 1000,
            "generation": 1, "identity": identity(), "ready": True, "first_data": False,
            "stored_bytes": 0, "first_fault": None, "admission_fault": None, "joined": False,
            "server_record_overflow": "UNKNOWN"}
    return [{**base, "event": "raw_status", "generation": 0, "identity": None, "ready": False},
            {**base, "event": "raw_ready", "elapsed_ns": 2000},
            {**base, "event": "raw_first_data", "first_data": True, "stored_bytes": 3840, "elapsed_ns": 3000}]


def cut(request, frame=0):
    return {"request": request, "generation": 4, "output_frame": frame,
            "epoch": request, "origin": 0, "ordinal": frame // 480 + 1}


def native_stream():
    return {"index": 11, "client": 12, "sink": 8, "sample_specification": "float32le 2ch 48000Hz",
            "channel_map": "front-left,front-right", "mute": False, "corked": False,
            "volume": {"front-left": {"value": 65536}, "front-right": {"value": 65536}},
            "properties": {"application.process.id": "20", "wallarium.group": "wlr-test"}}


PROTECTED_FIXTURE = {
    "PROTECTED_STATE": Path("/fixture/state/active-state.json"),
    "PROTECTED_SHA256": "5" * 64,
    "PROTECTED_REFERENCE": Path("/fixture/run/bindings/protected-reference.json"),
    "ENVELOPE_PATH": Path("/fixture/run/envelope.json"),
}
PROTECTED_ARGS = ["--protected-state", str(PROTECTED_FIXTURE["PROTECTED_STATE"]),
                  "--protected-sha256", PROTECTED_FIXTURE["PROTECTED_SHA256"],
                  "--protected-reference", str(PROTECTED_FIXTURE["PROTECTED_REFERENCE"])]


class ExactWitness(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Independently expand the fixed source PCM16, not the production WAV
        # converter nor any Rust producer implementation.
        cls.a, cls.b = expanded("A"), expanded("B")
        cls.n, cls.skip = 240000, 96000
        cls.payload = cls.a[cls.skip * 8:cls.n * 8] + cls.b[:96000 * 8]

    def compare(self, payload, **kwargs):
        return probe.compare_capture(payload, self.a, self.b, self.n, **kwargs)

    def test_literal_lcg_first_samples_nonzero_and_exact_f32(self):
        # Independent integer recurrence, including both channels and both roles.
        for role, seeds in probe.SEEDS.items():
            states = list(seeds)
            expected = []
            for _ in range(20):
                pair = []
                for ch in (0, 1):
                    states[ch] = (states[ch] * 1664525 + 1013904223) % (2 ** 32)
                    sample = (states[ch] >> 17) - 16384
                    pair.append(1 if sample == 0 else sample)
                expected.append(tuple(pair))
            self.assertEqual(list(struct.iter_unpack("<hh", probe.pcm16(role, 20))), expected)
            self.assertTrue(all(value != 0 for pair in expected for value in pair))
        self.assertEqual(probe.qualify_profile(self.a, self.b), self.a[144000 * 8:144960 * 8])

    def test_exact_match_one_offset_and_overflow_remains_unknown(self):
        result = self.compare(self.payload)
        self.assertEqual(result["status"], "REFERENCE_MATCH_IN_QUALIFIED_CAPTURE")
        self.assertEqual(result["offset"], -96000)
        self.assertEqual(result["preamble_capture_frame"], 48000)
        self.assertEqual(result["scored_capture_end"], self.n + 48000 - self.skip)
        self.assertEqual(result["server_record_overflow"], "UNKNOWN")
        self.assertEqual(result["physical_av"], "NOT_MEASURED")
        self.assertEqual(result["speaker"], "NOT_MEASURED")

    def test_240_stereo_left_right_zero_holes(self):
        frame = self.n - self.skip + 1000
        for channels in ((0, 1), (0,), (1,)):
            data = bytearray(self.payload)
            for index in range(frame, frame + 240):
                for channel in channels:
                    data[index * 8 + channel * 4:index * 8 + channel * 4 + 4] = b"\0" * 4
            with self.subTest(channels=channels):
                self.assertEqual(self.compare(data)["status"], "REFERENCE_MISMATCH")

    def test_deletion_and_duplication_240_256_compensated_length(self):
        at = (self.n - self.skip + 1000) * 8
        for frames in (240, 256):
            width = frames * 8
            deleted = self.payload[:at] + self.payload[at + width:] + self.b[96000 * 8:96000 * 8 + width]
            duplicate = (self.payload[:at] + self.payload[at:at + width] + self.payload[at:])[:len(self.payload)]
            for kind, data in (("delete", deleted), ("duplicate", duplicate)):
                with self.subTest(frames=frames, kind=kind):
                    self.assertEqual(len(data), len(self.payload))
                    self.assertEqual(self.compare(data)["status"], "REFERENCE_MISMATCH")

    def test_wrong_B_origin_gain_swap_role_and_continue_A(self):
        start = (self.n - self.skip) * 8
        tails = []
        for origin in (1, 32, 64):
            tails.append(("origin" + str(origin), self.b[origin * 8:(origin + 96000) * 8]))
        tails.extend((("continueA", self.a[self.n * 8:(self.n + 96000) * 8]),
                      ("wrongRole", self.a[:96000 * 8])))
        gain, swap = bytearray(self.b[:96000 * 8]), bytearray()
        for frame in range(96000):
            left, right = struct.unpack_from("<ff", self.b, frame * 8)
            struct.pack_into("<f", gain, frame * 8, left * .5)
            swap.extend(struct.pack("<ff", right, left))
        tails.extend((("leftGain", gain), ("swap", swap)))
        for label, tail in tails:
            with self.subTest(label=label):
                self.assertEqual(self.compare(self.payload[:start] + tail)["status"], "REFERENCE_MISMATCH")

    def test_acquisition_qualification_missing_tail_and_ambiguity_are_unknown(self):
        self.assertEqual(self.compare(self.payload[:(self.n + 47999 - self.skip) * 8])["status"], "UNKNOWN")
        changed = bytearray(self.payload)
        changed[(probe.QUAL_START - self.skip + 1) * 8] ^= 1
        self.assertEqual(self.compare(changed)["status"], "UNKNOWN")
        marker = self.a[144000 * 8:144960 * 8]
        changed = bytearray(self.payload)
        changed[1000 * 8:(1000 + 960) * 8] = marker
        self.assertEqual(self.compare(changed)["status"], "UNKNOWN")
        self.assertEqual(self.compare(self.payload, faults=["Hole"])["status"], "UNKNOWN")
        self.assertEqual(self.compare(self.payload, valid_prefix_frames=70000)["status"], "UNKNOWN")

    def test_validated_earlier_mismatch_survives_later_fault(self):
        changed = bytearray(self.payload)
        changed[(self.n - self.skip + 100) * 8] ^= 1
        result = self.compare(changed, valid_prefix_frames=200000, faults=["late Hole"])
        self.assertEqual(result["status"], "REFERENCE_MISMATCH")
        self.assertEqual(result["first_mismatch_output_frame"], self.n + 100)

    def test_declared_horizon_does_not_extend_and_strict_numbers(self):
        for value in (True, 240001, 191520, 312480):
            with self.subTest(value=value), self.assertRaises(probe.Unknown):
                probe.compare_capture(self.payload, self.a, self.b, value)
        with self.assertRaises(probe.Unknown):
            self.compare(self.payload + b"x")
        with self.assertRaises(probe.Unknown):
            self.compare(self.payload, valid_prefix_frames=True)
        with self.assertRaises(probe.Unknown):
            probe.qualify_profile(self.a[:100], self.b)
        changed = bytearray(self.b)
        changed[10 * 8:11 * 8] = self.a[144000 * 8:144001 * 8]
        # Whole preamble wrong-role alias is forbidden.
        changed[1000 * 8:1960 * 8] = self.a[144000 * 8:144960 * 8]
        with self.assertRaises(probe.Unknown):
            probe.qualify_profile(self.a, changed)

    def test_240_frame_channel_aliases_are_rejected_for_each_declared_shift(self):
        for shift in (1, 32, 64, 240, 256):
            changed = bytearray(self.a)
            # A period of this exact shift, with distinct values within each
            # period, avoids masking the check with a shorter-shift alias.
            for frame in range(10000, 10000 + 240 + shift):
                struct.pack_into("<f", changed, frame * 8, .125 + ((frame - 10000) % shift) / 4096.)
            with self.subTest(shift=shift), self.assertRaises(probe.Unknown):
                probe.qualify_profile(changed, self.b)


class ReceiptControls(unittest.TestCase):
    def test_default_main_is_read_only_and_never_launches_native(self):
        # artifacts/ is git-ignored: a fresh worktree does not have it yet.
        (probe.safe.ROOT / "artifacts").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=probe.safe.ROOT / "artifacts") as directory:
            output = Path(directory) / "never-created"
            argv = ["manager_audio_probe_v2.py", "--inputs", __file__, "--output", str(output),
                    *PROTECTED_ARGS]
            with mock.patch.object(sys, "argv", argv), mock.patch.object(probe, "inputs", return_value={}), \
                    mock.patch.multiple(probe, **PROTECTED_FIXTURE), \
                    mock.patch.object(probe.subprocess, "Popen", side_effect=AssertionError("native launch")), \
                    mock.patch.object(probe, "defaults", side_effect=AssertionError("audio inventory")), \
                    contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(probe.main(), 0)
            self.assertFalse(output.exists())

    def test_existing_cut_full_block_certificate(self):
        a, b = {"pid": 21, "request": 1, "sequence": 5}, {"pid": 22, "request": 2, "sequence": 6}
        controller = {"pid": 20, "starttime": 500}
        result = probe.cut_certificate(cut(1), cut(2, 240000), a, b, controller, "a" * 64)
        self.assertEqual(result["N"], 240000)
        self.assertEqual(result["last_accepted_A_frame_derived"], 239999)
        cases = [("generation", 0), ("origin", 1), ("ordinal", 500), ("request", True),
                 ("epoch", 1), ("output_frame", 240001), ("output_frame", 312480)]
        for key, value in cases:
            bad = cut(2, 240000)
            bad[key] = value
            with self.subTest(key=key, value=value), self.assertRaises(probe.Unknown):
                probe.cut_certificate(cut(1), bad, a, b, controller, "a" * 64)
        with self.assertRaises(probe.Unknown):
            probe.cut_certificate(cut(1), cut(2, 240000), a, {**b, "pid": 21}, controller, "a" * 64)

    def test_A_cut_is_qualified_before_observer_arm_or_B_preparation(self):
        self.assertEqual(probe.initial_cut(cut(1), 1), cut(1))
        for change in ({"output_frame": 480}, {"ordinal": 2}, {"generation": 0},
                       {"origin": 1}, {"request": True}, {"epoch": 2}):
            with self.subTest(change=change), self.assertRaises(probe.Unknown):
                probe.initial_cut({**cut(1), **change}, 1)

    def test_actual_RAW_arm_not_spectrum_and_sticky_fault_generation_route(self):
        rows = arm_rows()
        result = probe.ready(rows, "b" * 64, "wlr_audio_test_v2.monitor", 8, 7)
        self.assertEqual(result["generation"], 1)
        self.assertIsNone(probe.ready(rows[:-1], "b" * 64, "wlr_audio_test_v2.monitor", 8, 7))
        for change in ({"first_fault": "Hole"}, {"admission_fault": "FrameCap"}, {"generation": 2},
                       {"identity": {**identity(), "source_output": 10}}, {"ready": 1},
                       {"generation": True}, {"first_data": False}, {"stored_bytes": 0},
                       {"elapsed_ns": 500000001}):
            bad = copy.deepcopy(rows)
            bad[-1].update(change)
            with self.subTest(change=change), self.assertRaises(probe.Unknown):
                probe.ready(bad, "b" * 64, "wlr_audio_test_v2.monitor", 8, 7)
        with self.assertRaises(probe.Unknown):
            probe.ready(rows + [rows[-1]], "b" * 64, "wlr_audio_test_v2.monitor", 8, 7)

    def test_controller_only_stream_unity_and_renderer_no_lease(self):
        stream = native_stream()
        leases = {"20": {"dev": 1, "ino": 2}, "21": None, "22": None}
        self.assertEqual(probe.controller_census([stream], 8, 20, [21, 22], leases, "wlr-test"), [stream])
        for change in ({"sink": 9}, {"corked": True}, {"mute": True}, {"client": True},
                       {"sample_specification": "s16le 2ch 48000Hz"},
                       {"volume": {"front-left": {"value": 65535}, "front-right": {"value": 65536}}},
                       {"properties": {"application.process.id": "21", "wallarium.group": "wlr-test"}}):
            with self.subTest(change=change), self.assertRaises(probe.Unknown):
                probe.controller_census([{**stream, **change}], 8, 20, [21, 22], leases, "wlr-test")
        with self.assertRaises(probe.Unknown):
            probe.controller_census([stream, stream], 8, 20, [21, 22], leases, "wlr-test")
        with self.assertRaises(probe.Unknown):
            probe.controller_census([stream], 8, 20, [21, 22], {**leases, "21": {"ino": 3}}, "wlr-test")

    def test_duplicate_json_bool_and_nonfinite_are_rejected(self):
        for data in (b'{"a":1,"a":2}', b'{"a":NaN}', b'[]bad'):
            with self.subTest(data=data), self.assertRaises(probe.Unknown):
                probe.decode(data)
        for value in (True, -1, 1.0, "1"):
            with self.assertRaises(probe.Unknown):
                probe.integer(value, "hostile")

    def test_owned_f32_module_exact_identity_no_cached_unload_authority(self):
        sink = {"name": "wlr_audio_test_v2", "owner_module": 17}
        module = {"name": "module-null-sink", "argument":
                  "sink_name=wlr_audio_test_v2 format=float32le rate=48000 channels=2"}
        self.assertEqual(probe.module_identity([sink], [module], sink["name"], 17), 17)
        self.assertIsNone(probe.module_identity([], [], sink["name"], 17))
        self.assertEqual(probe.module_identity([sink], [{**module, "index": 17}], sink["name"], 17), 17)
        for sinks, modules, expected in (([sink], [module], 18), ([], [module], 17),
                                         ([sink], [module, module], 17),
                                         ([sink], [{**module, "index": 18}], 17),
                                         ([sink], [{**module, "index": True}], 17),
                                         ([sink], [{**module, "argument": module["argument"] + " format=s16le"}], 17)):
            with self.subTest(sinks=sinks, modules=modules), self.assertRaises(probe.Unknown):
                probe.module_identity(sinks, modules, sink["name"], expected)


class NativeLossStatusControls(unittest.TestCase):
    def test_sticky_stream_loss_captures_status_once_before_same_refusal(self):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.result, owner.deadline, owner.arm_live, owner.arm0 = {}, 125., True, 100.
        owner.native_acquisition_fault = "established stream disappeared"
        status = {"ok": True, "last_error": "injected native actor failure", "outputs": []}
        def current(_):
            self.assertEqual(owner.deadline, 110.)
            return status
        with mock.patch.object(probe.manager.Probe, "request", side_effect=current) as request:
            for _ in range(2):
                with self.assertRaisesRegex(probe.Unknown, "established stream disappeared; B preparation refused"):
                    owner.observer_checkpoint()
        request.assert_called_once_with("status")
        saved = owner.result["status_after_native_acquisition_fault"]
        self.assertEqual(saved["status"], status)
        self.assertLessEqual(saved["started_monotonic"], saved["completed_monotonic"])
        self.assertEqual(owner.deadline, 125.)
        self.assertEqual(owner.native_acquisition_fault, "established stream disappeared")

    def test_failed_status_snapshot_cannot_mask_loss_or_extend_deadline(self):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.result, owner.deadline, owner.arm_live, owner.arm0 = {}, 125., True, 100.
        owner.native_acquisition_fault = "sticky loss"
        with mock.patch.object(probe.manager.Probe, "request", side_effect=TimeoutError("unavailable")) as request:
            for _ in range(2):
                with self.assertRaisesRegex(probe.Unknown, "sticky loss; B preparation refused"):
                    owner.observer_checkpoint()
        request.assert_called_once_with("status")
        self.assertEqual(owner.result["status_after_native_acquisition_fault_error"]["error"],
                         "TimeoutError: unavailable")
        self.assertNotIn("status_after_native_acquisition_fault", owner.result)
        self.assertEqual(owner.deadline, 125.)
        self.assertEqual(owner.native_acquisition_fault, "sticky loss")


class NativeRouteDiagnosticControls(unittest.TestCase):
    def test_actual_decimal_client_identity_is_canonical_without_coercing_sink(self):
        stream = native_stream()
        string_client = {**stream, "client": "12"}
        probe.native_format(string_client)
        self.assertEqual(probe.native_identity(string_client), probe.native_identity(stream))
        for value in ("", "012", "+12", "-1", " 12", "12 ", "1.0", "１２", "4294967296", True, 12.0, None):
            with self.subTest(client=value), self.assertRaises(probe.Unknown):
                probe.native_format({**stream, "client": value})
        for value in ("8", "wlr_audio_test_v2", True, 8.0, None):
            with self.subTest(sink=value), self.assertRaises(probe.Unknown):
                probe.native_format({**stream, "sink": value})

    def test_misroute_retains_controller_raw_fields_before_unchanged_failure(self):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.manager_pin = ({"pid": 20}, 42)
        owner.worker_pins, owner.env = {}, {"XDG_RUNTIME_DIR": "/owned/runtime"}
        owner.group, owner.sink_index = "test-group", 8
        owner.samples, owner.result = [], {}
        owner.group_token = owner.lease_identity = owner.stream_identity = None
        owner.native_owner_qualified = owner.ordinary_stop_requested = False
        owner.initial_activation_confirmed = False
        owner.native_acquisition_fault = None
        witness = {"token": "wlr-test", "dev": 1, "ino": 2, "fd": "4"}
        wrong = {**native_stream(), "sink": 9, "client": "12", "corked": True}
        original_census = probe.controller_census
        def classify(*args, **kwargs):
            self.assertEqual(owner.result["last_native_census_input"]["related_streams"][0]["sink"], 9)
            return original_census(*args, **kwargs)
        with mock.patch.object(probe.manager, "live", return_value=True), \
                mock.patch.object(probe, "exact_lease", return_value=witness), \
                mock.patch.object(probe, "inventory", return_value=[wrong]), \
                mock.patch.object(probe, "controller_census", side_effect=classify):
            with self.assertRaisesRegex(probe.Unknown, "escaped private sink"):
                owner.observe_audio()
        self.assertEqual(owner.samples[-1]["own_sink_streams"], [])
        retained = owner.result["native_census_failure"]
        self.assertEqual(retained["private_sink_index"], 8)
        self.assertEqual(retained["related_streams"][0]["sink"], 9)
        self.assertEqual(retained["related_streams"][0]["client"], "12")
        self.assertTrue(retained["related_streams"][0]["corked"])
        self.assertIsNone(owner.stream_identity)

    def test_diagnostic_projection_is_bounded_and_never_changes_route_verdict(self):
        bad = {**native_stream(), "sink": "9", "client": "x" * 1000}
        evidence = probe.census_input_evidence([bad] * 20, 8, 20, [])
        self.assertEqual(len(evidence["related_streams"]), 8)
        self.assertTrue(evidence["overflow"])
        self.assertEqual(evidence["related_streams"][0]["sink"], "9")
        self.assertEqual(evidence["related_streams"][0]["client"],
                         {"json_type": "str", "value_not_exported": True})
        self.assertLess(len(probe.canonical(evidence)), 8192)
        escaped = {**bad, "sample_specification": "\u0001" * 64}
        escaped_evidence = probe.census_input_evidence([escaped] * 20, 8, 20, [])
        self.assertLessEqual(len(probe.canonical(escaped_evidence)), 8192)
        self.assertEqual(escaped_evidence["related_streams"][0]["sink"], "9")
        self.assertEqual(escaped_evidence["related_streams"][0]["sample_specification"],
                         {"json_type": "str", "value_not_exported": True})
        with self.assertRaisesRegex(probe.Unknown, "escaped private sink"):
            probe.controller_census([bad], 8, 20, [], {"20": {"dev": 1}}, "wlr-test")


class PrivateCacheEnvironmentControls(unittest.TestCase):
    def test_private_output_cache_is_forwarded_without_changing_nested_runtime(self):
        with tempfile.TemporaryDirectory() as tmp:
            output, runtime = Path(tmp) / "output", Path(tmp) / "runtime"
            output.mkdir()
            owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
            owner.args, owner.result = mock.Mock(output=output), {}
            nested = {"XDG_CACHE_HOME": str(runtime / "cache"), "XDG_RUNTIME_DIR": str(runtime),
                      "WAYLAND_DISPLAY": "nested-wayland", "PULSE_SERVER": "private-host-pulse"}
            def start(actual_runtime):
                self.assertEqual(actual_runtime, runtime)
                owner.nested, owner.env = dict(nested), dict(nested)
            with mock.patch.object(probe.manager.Probe, "start_nested", side_effect=start) as launch:
                owner.start_nested(runtime)
            launch.assert_called_once_with(runtime)
            cache = output / "audio-snapshot-cache"
            self.assertEqual(owner.env, {**nested, "XDG_CACHE_HOME": str(cache)})
            self.assertEqual(owner.nested, nested)
            info = cache.stat(follow_symlinks=False)
            self.assertEqual(info.st_mode & 0o7777, 0o700)
            self.assertEqual(info.st_uid, probe.os.getuid())
            self.assertEqual(owner.result["audio_snapshot_cache"]["path"], str(cache))
            self.assertEqual(owner.result["audio_snapshot_cache"]["dev"], info.st_dev)
            self.assertEqual(owner.result["audio_snapshot_cache"]["ino"], info.st_ino)
            self.assertEqual(list(cache.iterdir()), [])

    def test_existing_cache_directory_file_or_symlink_refuses_before_native_launch(self):
        for kind in ("directory", "file", "symlink"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp)
                cache = output / "audio-snapshot-cache"
                if kind == "directory":
                    cache.mkdir(mode=0o700)
                elif kind == "file":
                    cache.write_bytes(b"not an owned fresh cache")
                else:
                    cache.symlink_to(output, target_is_directory=True)
                owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
                owner.args, owner.result = mock.Mock(output=output), {}
                with mock.patch.object(probe.manager.Probe, "start_nested") as launch:
                    with self.assertRaises(FileExistsError):
                        owner.start_nested(output / "runtime")
                launch.assert_not_called()
                self.assertEqual(owner.result, {})


class WorkerPinFailureControls(unittest.TestCase):
    def test_exited_reported_worker_saves_actual_failure_status_and_refuses(self):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.result, owner.deadline, owner.arm_live = {}, 125., False
        row = {"worker": {"pid": 21, "request": 7}}
        status = {"ok": True, "outputs": [{"worker": None, "last_failure": "injected bootstrap failure"}]}
        with mock.patch.object(owner, "pin_worker", side_effect=FileNotFoundError("gone")), \
                mock.patch.object(probe.manager.Probe, "request", return_value=status) as request:
            with self.assertRaisesRegex(probe.Unknown, "native qualification refused"):
                owner.pin_reported_worker(row)
        request.assert_called_once_with("status")
        self.assertEqual(owner.result["manager_status_at_worker_pin_failure"], status)
        self.assertEqual(owner.result["worker_pin_failure"]["pid"], 21)
        self.assertIn("FileNotFoundError", owner.result["worker_pin_failure"]["error"])
        self.assertEqual(owner.deadline, 125.)

    def test_failed_status_diagnostic_preserves_primary_and_raw_deadline(self):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.result, owner.deadline, owner.arm_live, owner.arm0 = {}, 125., True, 100.
        def status(_):
            self.assertEqual(owner.deadline, 110.)
            raise TimeoutError("diagnostic unavailable")
        with mock.patch.object(owner, "pin_worker", side_effect=RuntimeError("owned lifetime ended")), \
                mock.patch.object(probe.manager.Probe, "request", side_effect=status) as request:
            with self.assertRaisesRegex(probe.Unknown, "native qualification refused"):
                owner.pin_reported_worker({"worker": {"pid": 21, "request": 7}})
        request.assert_called_once_with("status")
        self.assertEqual(owner.deadline, 125.)
        self.assertEqual(owner.result["manager_status_at_worker_pin_failure_error"],
                         "TimeoutError: diagnostic unavailable")
        self.assertNotIn("manager_status_at_worker_pin_failure", owner.result)


class PrivateEndpointSchemaControls(unittest.TestCase):
    def endpoints(self):
        # Literal pactl field shapes observed in the retained read-only schema
        # diagnosis (25673a00...), normalized to our first-party private profile.
        # Source monitor_source is a sink NAME; monitor_of_sink is absent.
        profile = {"owner_module": 17, "sample_specification": "float32le 2ch 48000Hz",
                   "channel_map": "front-left,front-right", "mute": False,
                   "volume": {"front-left": {"value": 65536}, "front-right": {"value": 65536}}}
        name = "wlr_audio_test_v2"
        sink = {**copy.deepcopy(profile), "index": 8, "name": name, "monitor_source": name + ".monitor"}
        source = {**copy.deepcopy(profile), "index": 7, "name": name + ".monitor", "monitor_source": name}
        module = {"name": "module-null-sink", "argument":
                  "sink_name=wlr_audio_test_v2 format=float32le rate=48000 channels=2"}
        return [sink], [source], [module]

    def check(self, endpoints):
        return probe.private_endpoints(*endpoints, "wlr_audio_test_v2", 17)

    def test_actual_named_reciprocal_schema_binds_numeric_owners_and_indices(self):
        endpoints = self.endpoints()
        self.assertNotIn("monitor_of_sink", endpoints[1][0])
        self.assertEqual(self.check(endpoints), (8, 7))
        endpoints[2][0]["index"] = 17
        self.assertEqual(self.check(endpoints), (8, 7))

    def test_numeric_schema_and_all_present_mixed_witnesses(self):
        endpoints = self.endpoints()
        endpoints[0][0]["monitor_source"] = 7
        endpoints[1][0].pop("monitor_source")
        endpoints[1][0]["monitor_of_sink"] = 8
        self.assertEqual(self.check(endpoints), (8, 7))
        endpoints[1][0]["monitor_source"] = "wlr_audio_test_v2"
        self.assertEqual(self.check(endpoints), (8, 7))
        for value in (9, True, "8", None):
            endpoints[1][0]["monitor_of_sink"] = value
            with self.subTest(reverse=value), self.assertRaises(probe.Unknown):
                self.check(endpoints)

    def test_names_alone_wrong_links_owners_and_numeric_identity_are_refused(self):
        changes = [
            (0, "monitor_source", "other.monitor"), (0, "monitor_source", 9),
            (0, "monitor_source", True), (0, "monitor_source", None),
            (1, "monitor_source", "other"), (1, "monitor_source", 8),
            (1, "monitor_source", ""), (1, "monitor_source", None),
            (0, "owner_module", 18), (1, "owner_module", 18),
            (0, "owner_module", True), (1, "owner_module", None),
            (0, "index", True), (1, "index", "7"), (1, "index", -1),
            (0, "name", "other"), (1, "name", "other.monitor"),
        ]
        for kind, key, value in changes:
            endpoints = self.endpoints()
            endpoints[kind][0][key] = value
            with self.subTest(kind=kind, key=key, value=value), self.assertRaises(probe.Unknown):
                self.check(endpoints)
        for kind, key in ((0, "monitor_source"), (1, "monitor_source"),
                          (0, "owner_module"), (1, "owner_module"), (1, "index")):
            endpoints = self.endpoints()
            endpoints[kind][0].pop(key)
            with self.subTest(missing=(kind, key)), self.assertRaises(probe.Unknown):
                self.check(endpoints)

    def test_ambiguous_census_and_module_mismatch_are_refused(self):
        for kind in (0, 1, 2):
            endpoints = self.endpoints()
            endpoints[kind].append(copy.deepcopy(endpoints[kind][0]))
            with self.subTest(duplicate=kind), self.assertRaises(probe.Unknown):
                self.check(endpoints)
            endpoints = self.endpoints()
            endpoints[kind].clear()
            with self.subTest(missing=kind), self.assertRaises(probe.Unknown):
                self.check(endpoints)
        for kind in (0, 1):
            endpoints = self.endpoints()
            endpoints[kind].append({**endpoints[kind][0], "name": "unrelated"})
            with self.subTest(index_alias=kind), self.assertRaises(probe.Unknown):
                self.check(endpoints)
        for change in ({"index": 18}, {"name": "module-other"},
                       {"argument": "sink_name=wlr_audio_test_v2 format=s16le rate=48000 channels=2"}):
            endpoints = self.endpoints()
            endpoints[2][0].update(change)
            with self.subTest(module_change=change), self.assertRaises(probe.Unknown):
                self.check(endpoints)

    def test_private_endpoint_sample_map_mute_and_unity_remain_required(self):
        changes = [
            {"sample_specification": "s16le 2ch 48000Hz"},
            {"channel_map": "front-right,front-left"}, {"mute": True}, {"mute": 0},
            {"volume": {"front-left": {"value": 65535}, "front-right": {"value": 65536}}},
            {"volume": {"front-left": {"value": True}, "front-right": {"value": 65536}}},
            {"volume": {"front-left": {"value": 65536}}}, {"volume": None},
            {"volume": {"front-left": None, "front-right": {"value": 65536}}},
        ]
        for kind in (0, 1):
            for change in changes:
                endpoints = self.endpoints()
                endpoints[kind][0].update(change)
                with self.subTest(kind=kind, change=change), self.assertRaises(probe.Unknown):
                    self.check(endpoints)


class BSocketTimingControls(unittest.TestCase):
    def attempt(self, *, checkpoint_delay=0., connect_delay=0., hello_delay=0., offer_delay=0.,
                send_delay=0., checkpoint_fault=False, proof_at=None):
        now = [104.01]
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.arm0, owner.deadline = 100., 125.
        owner.initial_activation_confirmed, owner.native_owner_qualified = True, True
        owner.ordinary_stop_requested = False
        owner.native_acquisition_fault = None
        owner.manager_pin = ({"pid": 20}, 42)
        owner.state, owner.output = Path("/owned/state"), "nested-output"
        owner.data, owner.result = {"peer_scene": Path("/first-party/B")}, {"events": []}
        owner.assignment = mock.Mock(return_value={"project": "/first-party/B"})
        def checkpoint():
            now[0] += checkpoint_delay
            if checkpoint_fault:
                owner.native_acquisition_fault = "established owner lost in presend local checkpoint"
        owner.b_send_checkpoint = mock.Mock(side_effect=checkpoint)
        owner.tick = mock.Mock(side_effect=AssertionError("blocking tick at B command point"))
        def freshness(at=None):
            if proof_at is not None and not 0 <= at - proof_at <= probe.B_COMMAND_SLACK:
                raise probe.Unknown("injected stale proof at actual write fence")
        owner.require_b_freshness = mock.Mock(side_effect=freshness)

        class Connection:
            def __init__(self):
                self.sent, self.receives, self.timeouts = [], 0, []

            def __enter__(self):
                return self

            def __exit__(self, *unused):
                return False

            def settimeout(self, value):
                self.timeouts.append(value)

            def connect(self, address):
                now[0] += connect_delay

            def getsockopt(self, *unused):
                return struct.pack("3i", 20, probe.os.getuid(), 0)

            def sendall(self, frame):
                value = probe.decode(frame)
                self.sent.append((now[0], value))
                if "hello" not in value:
                    now[0] += send_delay

            def recv(self, count):
                self.receives += 1
                if self.receives == 1:
                    now[0] += hello_delay
                    return b'{"hello":{"protocol":2,"server":"test","capabilities":[]}}\n'
                if self.receives == 2:
                    now[0] += offer_delay
                    return b'{"id":1,"offer":{"token":7,"meaning":"test"}}\n'
                return b'{"id":1,"result":{"type":"accepted","revision":7,"status":{"diagnostics":{"outputs":[]}}}}\n'

        connection, failure = Connection(), None
        with mock.patch.object(probe.time, "monotonic", side_effect=lambda: now[0]), \
                mock.patch.object(probe.socket, "socket", return_value=connection), \
                mock.patch.object(probe.manager, "live", return_value=True):
            try:
                owner.apply_b()
            except probe.Unknown as error:
                failure = error
        return owner, connection, failure

    def test_inner_checkpoint_delay_refuses_before_any_B_socket_send(self):
        owner, connection, failure = self.attempt(checkpoint_delay=.1)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(connection.sent, [])
        self.assertEqual(owner.result["events"], [])

    def test_inner_local_checkpoint_sticky_owner_loss_refuses_before_any_B_socket_send(self):
        owner, connection, failure = self.attempt(checkpoint_fault=True)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(connection.sent, [])
        self.assertEqual(owner.result["events"], [])
        self.assertIsNotNone(owner.native_acquisition_fault)

    def test_connect_delay_refuses_after_peer_check_before_any_B_socket_send(self):
        owner, connection, failure = self.attempt(connect_delay=.1)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(connection.sent, [])
        self.assertEqual(owner.result["events"], [])

    def test_actual_socket_boundary_timestamp_follows_presend_work(self):
        owner, connection, failure = self.attempt(checkpoint_delay=.005, connect_delay=.02)
        self.assertIsNone(failure)
        self.assertEqual(len(connection.sent), 3)
        self.assertEqual([frame for _, frame in connection.sent], [
            {"hello": {"protocol": 2, "client": "manager-audio-probe-v2"}},
            {"id": 1, "request": {"type": "apply", "outputs": ["nested-output"],
                                  "config": {"version": 10, "assignments": [{"project": "/first-party/B"}]}}},
            {"id": 1, "accept": 7},
        ])
        events = owner.result["events"][:2]
        self.assertEqual([row["phase"] for row in events], ["proposal", "accept"])
        for event, (at, _), expected in zip(events, connection.sent[1:], (104.04, 104.045)):
            self.assertEqual(event["command_monotonic"], at)
            self.assertAlmostEqual(at, expected)
            self.assertLessEqual(event["socket_send_completed_monotonic"], 104.05)
        self.assertTrue(all(0 < timeout <= .05 for timeout in connection.timeouts[:-1]))
        self.assertLessEqual(connection.timeouts[-1], probe.RAW_WALL)

    def test_delayed_hello_never_sends_apply_past_fixed_B_deadline(self):
        _, connection, failure = self.attempt(hello_delay=.1)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(len(connection.sent), 1)
        self.assertIn("hello", connection.sent[0][1])

    def test_delayed_offer_never_sends_accept_past_fixed_B_deadline(self):
        _, connection, failure = self.attempt(offer_delay=.1)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(len(connection.sent), 2)
        self.assertEqual(connection.sent[1][1]["request"]["type"], "apply")

    def test_write_crossing_command_deadline_cannot_qualify_timing(self):
        owner, connection, failure = self.attempt(send_delay=.1)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(len(connection.sent), 2)
        self.assertGreater(owner.result["events"][0]["socket_send_completed_monotonic"], 104.05)


class EstablishedOwnerControls(unittest.TestCase):
    def owner(self, *, qualified=True, stopping=False):
        owner = probe.PersistentProbe.__new__(probe.PersistentProbe)
        owner.manager_pin = ({"pid": 20}, 42)
        owner.worker_pins, owner.env = {}, {"XDG_RUNTIME_DIR": "/owned/runtime"}
        owner.group, owner.sink_index = "test-group", 8
        owner.samples, owner.result = [], {}
        owner.group_token = owner.lease_identity = owner.stream_identity = None
        owner.native_owner_qualified, owner.ordinary_stop_requested = qualified, stopping
        owner.initial_activation_confirmed = qualified
        owner.native_acquisition_fault = None
        return owner

    def observations(self, owner, states):
        witness = {"token": "wlr-test", "dev": 1, "ino": 2, "fd": "4"}
        with mock.patch.object(probe.manager, "live", return_value=True), \
                mock.patch.object(probe, "exact_lease", side_effect=[witness if state else None for state in states]), \
                mock.patch.object(probe, "inventory", side_effect=[[native_stream()] if state else [] for state in states]):
            for _ in states:
                owner.observe_audio()

    def test_stable_absent_reappeared_owner_loss_is_sticky_and_B_refused(self):
        owner = self.owner()
        self.observations(owner, [True, False, True])
        self.assertIsNone(owner.samples[0]["native_acquisition_fault"])
        fault = owner.samples[1]["native_acquisition_fault"]
        self.assertIsInstance(fault, str)
        self.assertEqual(owner.samples[1]["own_sink_streams"], [])
        self.assertEqual(owner.samples[1]["leases"], {"20": None})
        self.assertEqual(owner.samples[2]["native_acquisition_fault"], fault)
        self.assertEqual(owner.result["native_acquisition_fault"], fault)
        self.assertEqual(owner.native_acquisition_fault, fault)
        with self.assertRaises(probe.Unknown):
            owner.observer_checkpoint(require_arm=True)

    def test_post_tail_owner_loss_invalidates_exact_PCM_match(self):
        a, b = expanded("A"), expanded("B")
        n, skip = 240000, 96000
        payload = a[skip * 8:n * 8] + b[:96000 * 8]
        before = probe.compare_capture(payload, a, b, n)
        self.assertEqual(before["verdict"], "MATCH")
        owner = self.owner()
        # Entire scored B tail is already present. Subsequent monitor silence
        # cannot excuse a disappeared established controller contributor.
        self.observations(owner, [True, False, True])
        after = probe.compare_capture(payload, a, b, n, faults=[owner.native_acquisition_fault])
        self.assertEqual(after["verdict"], "UNKNOWN")
        self.assertEqual(after["qualification"], "EXACT")

    def test_startup_and_explicit_Stop_allow_absence_without_clearing_prior_loss(self):
        for qualified, stopping in ((False, False), (True, True)):
            with self.subTest(qualified=qualified, stopping=stopping):
                owner = self.owner(qualified=qualified, stopping=stopping)
                self.observations(owner, [False])
                self.assertIsNone(owner.native_acquisition_fault)
        owner = self.owner()
        self.observations(owner, [True, False])
        original = owner.native_acquisition_fault
        owner.ordinary_stop_requested = True
        self.observations(owner, [True, False])
        self.assertEqual(owner.native_acquisition_fault, original)


class RawFormatControls(unittest.TestCase):
    def make_files(self, root, payload, change=None):
        # Literal current RawFiles::persist format. Attempt/Ready have no frame
        # range; Data is max480frames; Stopped is distinct from postjoin receipt.
        binding, route = "b" * 64, identity()
        envelope = {"binding": binding, "format": "f32le", "rate": 48000, "channels": 2,
                    "max_frames": 384000, "max_events": 4096, "generation_final": 1,
                    "stored_bytes": len(payload), "server_record_overflow": "UNKNOWN"}
        events = []
        def event(kind, **values):
            row = {"event": kind, "observed_ns": len(events) * 10000, "generation": 1,
                   "ordinal": len(events), "chunk_ordinal": 0, "first_capture_frame": None,
                   "frames": None, "observed_bytes": 0, "raw_range": None,
                   "identity": route, "latency_advisory": None, "read_index_advisory": None}
            row.update(values)
            events.append(row)
        event("Attempt", identity=None)
        event("Ready")
        for chunk, offset in enumerate(range(0, len(payload), 3840)):
            width = min(3840, len(payload) - offset)
            event("Data", chunk_ordinal=chunk, first_capture_frame=offset // 8,
                  frames=width // 8, observed_bytes=width, raw_range=[offset, width])
        event("Stopped", chunk_ordinal=(len(payload) + 3839) // 3840)
        receipt = {"schema": "monitor-raw-postjoin-v1", "binding": binding, "finalized": False,
                   "declared_wall_ns": 7500000000, "observer_failed": False, "first_ready_ns": 10000,
                   "first_data_ns": 20000, "capture_stopped_ns": 7500000000,
                   "acquisition": "PENDING_OPERATOR_FINALIZATION", "continuity": "NOT_EVALUATED",
                   "joined": True, "stopped": True, "generation": 1, "observed_bytes": len(payload),
                   "observed_frames": len(payload) // 8, "stored_bytes": len(payload),
                   "stored_frames": len(payload) // 8, "written_payload_bytes": len(payload),
                   "events": len(events), "counts_match": True, "write_failed": False,
                   "first_fault": None, "admission_fault": None, "server_record_overflow": "UNKNOWN",
                   "payload_sha256": None, "metadata_sha256": None}
        header = {"event": "header", **envelope, "events": len(events)}
        footer = {"event": "footer", **envelope, "events": len(events), "joined": True,
                  "stored_frames": len(payload) // 8, "first_fault": None, "admission_fault": None}
        if change:
            change(events, receipt, header, footer)
        metadata = b"".join(json.dumps(row, separators=(",", ":")).encode() + b"\n"
                            for row in [header, *events, footer])
        receipt["written_event_bytes"] = len(metadata)
        (root / "capture.f32le").write_bytes(payload)
        (root / "capture.events.jsonl").write_bytes(metadata)
        (root / "capture.receipt.json").write_text(json.dumps(receipt) + "\n")
        return {"generation": 1, "identity": route}

    def test_actual_raw_data_chunk_ranges_counts_hash_and_attempt_null_identity(self):
        payload = struct.pack("<ff", .25, -.125) * 1000
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            armed = self.make_files(root, payload)
            actual, faults, prefix, hashes = probe.load_capture(root, "b" * 64, armed)
            self.assertEqual(actual, payload)
            self.assertEqual(faults, [])
            self.assertEqual(prefix, 1000)
            self.assertEqual(hashes["actual_events"], 6)
            self.assertEqual(hashes["server_record_overflow"], "UNKNOWN")
            pinned = {key: hashes[key] for key in ("payload_sha256", "metadata_sha256", "receipt_sha256")}
            self.assertEqual(probe.load_capture(root, "b" * 64, armed, pinned)[2], 1000)
            (root / "capture.f32le").write_bytes(b"x" + payload[1:])
            with self.assertRaises(probe.Unknown):
                probe.load_capture(root, "b" * 64, armed, pinned)

    def test_hole_generation_cap_and_metadata_gap_cannot_be_intact(self):
        payload = struct.pack("<ff", .25, -.125) * 1000
        changes = [lambda e, r, h, f: e[3].update(event="Hole", raw_range=None),
                   lambda e, r, h, f: e[3].update(generation=2),
                   lambda e, r, h, f: e[3].update(chunk_ordinal=50),
                   lambda e, r, h, f: e[3].update(first_capture_frame=481),
                   lambda e, r, h, f: r.update(first_fault="FrameCap", admission_fault="FrameCap"),
                   lambda e, r, h, f: e[3].update(identity={**identity(), "sink": 40})]
        for change in changes:
            with self.subTest(change=change), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                armed = self.make_files(root, payload, change)
                try:
                    _, faults, prefix, _ = probe.load_capture(root, "b" * 64, armed)
                except probe.Unknown:
                    continue
                self.assertTrue(faults)
                self.assertLessEqual(prefix, 1000)

    def test_clean_requested_stop_is_intact_but_terminal_disconnect_stays_a_fault(self):
        payload = struct.pack("<ff", .25, -.125) * 1000
        def disconnect(events, receipt, header, footer):
            stopped = events.pop()
            events.append({**stopped, "event": "Disconnect"})
            events.append({**stopped, "ordinal": stopped["ordinal"] + 1,
                           "observed_ns": stopped["observed_ns"] + 10000})
            receipt["events"] = header["events"] = footer["events"] = len(events)
        for change in (None, disconnect):
            with self.subTest(disconnect=change is not None), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                armed = self.make_files(root, payload, change)
                actual, faults, prefix, _ = probe.load_capture(root, "b" * 64, armed)
                self.assertEqual(actual, payload)
                self.assertEqual(prefix, 1000)
                self.assertEqual(faults, [] if change is None else ["Disconnect"])

    def test_malformed_bool_count_cap_and_length_never_load_as_intact(self):
        payload = struct.pack("<ff", .25, -.125) * 1000
        changes = [lambda e, r, h, f: r.update(stored_frames=True),
                   lambda e, r, h, f: r.update(counts_match=1),
                   lambda e, r, h, f: r.update(stopped=False),
                   lambda e, r, h, f: h.update(max_frames=384001),
                   lambda e, r, h, f: r.update(observed_bytes=len(payload) + 8),
                   lambda e, r, h, f: e[2].update(ordinal=True),
                   lambda e, r, h, f: e[2].update(raw_range=[True, 3840]),
                   lambda e, r, h, f: e[2].update(raw_range=[False, 3840]),
                   lambda e, r, h, f: e[2].update(identity={**identity(), "source": 7.0}),
                   lambda e, r, h, f: f.update(joined=False)]
        for change in changes:
            with self.subTest(change=change), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                armed = self.make_files(root, payload, change)
                try:
                    _, faults, _, _ = probe.load_capture(root, "b" * 64, armed)
                except probe.Unknown:
                    continue
                self.assertTrue(faults)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            armed = self.make_files(root, payload)
            (root / "capture.f32le").write_bytes(payload + b"x")
            with self.assertRaises(probe.Unknown):
                probe.load_capture(root, "b" * 64, armed)

    def test_nonfinite_data_breaks_trusted_prefix(self):
        payload = struct.pack("<ff", .25, -.125) * 1000
        changed = bytearray(payload)
        struct.pack_into("<f", changed, 600 * 8, float("nan"))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            armed = self.make_files(root, changed)
            _, faults, prefix, _ = probe.load_capture(root, "b" * 64, armed)
            self.assertIn("nonfinite", faults)
            self.assertEqual(prefix, 480)

    def test_postjoin_late_hole_retains_intact_earlier_mismatch(self):
        a, b = expanded("A"), expanded("B")
        n, skip = 240000, 96000
        payload = bytearray(a[skip * 8:n * 8] + b[:96000 * 8])
        payload[(n - skip + 100) * 8] ^= 1
        def late_hole(events, receipt, header, footer):
            stopped = events.pop()
            hole = {**stopped, "event": "Hole", "first_capture_frame": len(payload) // 8,
                    "frames": 240, "observed_bytes": 1920, "raw_range": None}
            events.append(hole)
            events.append({**stopped, "ordinal": stopped["ordinal"] + 1,
                           "observed_ns": stopped["observed_ns"] + 10000})
            receipt.update(first_fault="Hole", observed_bytes=len(payload) + 1920,
                           observed_frames=len(payload) // 8 + 240, events=len(events))
            header["events"] = footer["events"] = len(events)
            footer["first_fault"] = "Hole"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            armed = self.make_files(root, payload, late_hole)
            actual, faults, prefix, _ = probe.load_capture(root, "b" * 64, armed)
            self.assertIn("Hole", faults)
            self.assertEqual(prefix, len(payload) // 8)
            result = probe.compare_capture(actual, a, b, n, prefix, faults)
            self.assertEqual(result["verdict"], "FAIL")
            self.assertEqual(result["first_mismatch_output_frame"], n + 100)

    def test_WAV_independent_header_hash_and_role_validation(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "reference.wav"
            probe.write_reference(path, "A")
            data = path.read_bytes()
            with wave.open(io.BytesIO(data), "rb") as source:
                self.assertEqual(source.getparams()[:4], (2, 2, 48000, 768000))
            result = probe.reference(path, "A", probe.digest(data))
            self.assertEqual(result[:160], expanded("A")[:160])
            with self.assertRaises(probe.Unknown):
                probe.reference(path, "A", "0" * 64)
            with self.assertRaises(probe.Unknown):
                probe.reference(path, "B", probe.digest(data))
            with self.assertRaises(FileExistsError):
                probe.write_reference(path, "A")


class ManagedProtectedOwnersControls(unittest.TestCase):
    def setUp(self):
        protected = mock.patch.multiple(probe, **PROTECTED_FIXTURE)
        protected.start()
        self.addCleanup(protected.stop)
        def record(pid, parent, output=None):
            value = {"pid": pid, "starttime": 1000 + pid, "exe": "/fixture/engine",
                     "cwd": "/fixture", "argv": ["engine", str(pid)], "env": {"FIXTURE": str(pid)}}
            if output is not None:
                value["output"] = output
            return value
        self.rows = {pid: record(pid, parent, output) for pid, parent, output in
                     [(101, 1, None), (102, 101, "eDP-1"), (103, 101, "HDMI-A-1"),
                      (104, 102, None), (105, 103, None)]}
        self.identities = {str(pid): {"pid": pid, "ppid": parent, "starttime": 1000 + pid,
                                      "exe": "/fixture/engine"}
                           for pid, parent in [(101, 1), (102, 101), (103, 101), (104, 102), (105, 103)]}
        self.files = {pid: [11, 20 + pid, 4096, "e" * 64] for pid in self.rows}
        self.state = {"phase": "running", "project": "/fixture/1888636115",
                      "manager": self.rows[101], "rust_processes": [self.rows[102], self.rows[103]]}
        def expected(pid):
            return {**copy.deepcopy(self.rows[pid]), "exe_sha256": "e" * 64,
                    "executable_identity": self.files[pid]}
        self.reference = {"status": "FRESH_OPERATOR_VERIFIED_MANAGED_ABSTRACT",
                          "state_path": str(probe.PROTECTED_STATE), "state_sha256": probe.PROTECTED_SHA256,
                          "project": self.state["project"], "expected_manager": expected(101),
                          "expected_roots": [expected(102), expected(103)],
                          "expected_descendants": {str(pid): {"snapshot": copy.deepcopy(self.rows[pid]),
                              "identity": self.identities[str(pid)], "executable_identity": self.files[pid]}
                              for pid in (104, 105)}}
        self.current = copy.deepcopy(self.rows)
        self.descendants = {pid: self.identities[str(pid)] for pid in (104, 105)}
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(mock.patch.object(probe.safe, "PROTECTED", ()))
        self.stack.enter_context(mock.patch.object(probe.safe, "fingerprint", return_value=probe.PROTECTED_SHA256))
        self.stack.enter_context(mock.patch.object(probe.manager, "read_json", side_effect=lambda path:
            self.state if path == probe.PROTECTED_STATE else self.reference))
        self.stack.enter_context(mock.patch.object(probe.safe, "descendants", side_effect=lambda roots:
            copy.deepcopy(self.descendants)))
        self.stack.enter_context(mock.patch.object(probe.safe, "identity", side_effect=lambda pid:
            copy.deepcopy(self.identities[str(pid)])))
        self.stack.enter_context(mock.patch.object(probe.manager.trial, "snapshot", side_effect=lambda pid:
            {k: v for k, v in copy.deepcopy(self.current[pid]).items() if k != "output"}))
        self.stack.enter_context(mock.patch.object(probe.manager.trial, "file_identity", side_effect=lambda path:
            self.files[int(path.parent.name)]))
        # Independent inherited schema: its owner census already excludes output
        # annotations and retains exact executable identity and process snapshot.
        inherited = {str(pid): {**self.identities[str(pid)],
            "snapshot_sha256": probe.digest(json.dumps({k: v for k, v in self.rows[pid].items()
                                                       if k != "output"}, sort_keys=True).encode()),
            "executable_identity": self.files[pid]} for pid in (102, 103)}
        self.stack.enter_context(mock.patch.object(probe.manager, "protected_snapshot", return_value=inherited))

    def test_child_denylist_contains_manager_engines_and_all_script_descendants(self):
        result = probe.managed_protected_snapshot(probe.PROTECTED_STATE)
        self.assertEqual(set(result), {"101", "102", "103", "104", "105"})
        self.assertEqual(probe.safe.PROTECTED, (101, 102, 103, 104, 105))
        self.assertEqual(result["101"]["executable_identity"], self.files[101])
        self.assertEqual(result["104"]["ppid"], 102)
        # A newly observed descendant is protected before the topology refusal.
        self.descendants[106] = {"pid": 106, "ppid": 101, "starttime": 1106, "exe": "/fixture/new"}
        with self.assertRaisesRegex(probe.Unknown, "topology changed"):
            probe.managed_protected_snapshot(probe.PROTECTED_STATE)
        self.assertIn(106, probe.safe.PROTECTED)

    def test_changed_manager_engine_or_descendant_environment_refuses_with_denylist_retained(self):
        for pid in (101, 102, 104):
            with self.subTest(pid=pid):
                self.current[pid]["env"]["FIXTURE"] = "changed"
                with self.assertRaisesRegex(probe.Unknown, "environment changed"):
                    probe.managed_protected_snapshot(probe.PROTECTED_STATE)
                self.assertEqual(probe.safe.PROTECTED, (101, 102, 103, 104, 105))
                self.current[pid] = copy.deepcopy(self.rows[pid])

    def test_pending_topology_or_final_roles_refuses_before_input_native_or_output_work(self):
        self.reference["status"] = "SOURCE_ONLY_SAVED_IDENTITIES_FRESH_TOPOLOGY_PENDING"
        with self.assertRaisesRegex(probe.Unknown, "topology binding pending"):
            probe.managed_protected_snapshot(probe.PROTECTED_STATE)
        for reference_status in ("SOURCE_ONLY_SAVED_IDENTITIES_FRESH_TOPOLOGY_PENDING",
                                 "FRESH_OPERATOR_VERIFIED_MANAGED_ABSTRACT"):
            self.reference["status"] = reference_status
            with mock.patch.object(probe.manager, "read_json", side_effect=lambda path:
                    self.reference if path == probe.PROTECTED_REFERENCE else {"status": "SOURCE_ONLY"}), \
                    mock.patch.object(sys, "argv", ["probe", "--inputs", "/fixture/inputs.json",
                                                   "--output", "/fixture/not-created", "--run",
                                                   *PROTECTED_ARGS]), \
                    mock.patch.object(probe, "inputs") as inputs, \
                    mock.patch.object(probe, "defaults") as defaults, \
                    mock.patch.object(probe.subprocess, "check_output") as launch:
                with self.assertRaisesRegex(probe.Unknown, "source-only packet cannot run"):
                    probe.main()
                inputs.assert_not_called()
                defaults.assert_not_called()
                launch.assert_not_called()


class AcquisitionPhaseControls(unittest.TestCase):
    def owner(self, *, active=False, qualified=False):
        owner = EstablishedOwnerControls.owner(self, qualified=qualified)
        owner.initial_activation_confirmed = active
        return owner

    @contextlib.contextmanager
    def census(self, owner, rows, *, witness=True):
        lease = {"token": "wlr-test", "dev": 1, "ino": 2, "fd": "4"}
        with mock.patch.object(probe.manager, "live", return_value=True), \
                mock.patch.object(probe, "exact_lease", return_value=lease if witness else None), \
                mock.patch.object(probe, "inventory", return_value=rows):
            yield owner.observe_audio

    def test_pre_ACTIVE_missing_corked_and_uncorked_are_provisional_without_RAW_or_B(self):
        for rows in ([], [{**native_stream(), "corked": True}], [native_stream()]):
            with self.subTest(rows=rows):
                owner = self.owner()
                with self.census(owner, rows) as observe:
                    own, _ = observe()
                self.assertEqual(own, rows)
                self.assertFalse(owner.native_owner_qualified)
                self.assertFalse(owner.samples[-1]["initial_activation_confirmed"])
                self.assertFalse(owner.samples[-1]["native_owner_qualified"])
                self.assertIsNone(owner.native_acquisition_fault)
                with mock.patch.object(probe.subprocess, "Popen") as launch, \
                        mock.patch.object(probe.socket, "socket") as socket:
                    with self.assertRaisesRegex(probe.Unknown, "authenticated ACTIVE"):
                        owner.positive_owner()
                    with self.assertRaisesRegex(probe.Unknown, "qualified live"):
                        owner.start_observer()
                    with self.assertRaisesRegex(probe.Unknown, "qualified live"):
                        owner.apply_b()
                    launch.assert_not_called()
                    socket.assert_not_called()
                self.assertFalse(owner.native_owner_qualified)

    def test_provisional_corked_never_excuses_invalid_owner_route_lease_format_or_unity(self):
        base = {**native_stream(), "corked": True}
        for change in ({"sink": 9}, {"mute": True}, {"corked": 1}, {"client": True},
                       {"sample_specification": "s16le 2ch 48000Hz"},
                       {"channel_map": "front-right,front-left"},
                       {"volume": {"front-left": {"value": 65535}, "front-right": {"value": 65536}}},
                       {"properties": {"application.process.id": "21", "wallarium.group": "wlr-test"}},
                       {"properties": {"application.process.id": "20", "wallarium.group": "wrong"}}):
            with self.subTest(change=change):
                owner = self.owner()
                with self.census(owner, [{**base, **change}]) as observe, self.assertRaises(probe.Unknown):
                    observe()
                self.assertFalse(owner.native_owner_qualified)
        owner = self.owner()
        with self.census(owner, [base], witness=False) as observe, self.assertRaises(probe.Unknown):
            observe()
        with self.census(owner, [base, base]) as observe, self.assertRaises(probe.Unknown):
            observe()

    def test_only_existing_authenticated_matching_ACTIVE_status_grants_activation_authority(self):
        project = Path("/first-party/A")
        active = {"stage": probe.manager.ACTIVE, "confirmed": {"project": str(project)},
                  "desired": {"project": str(project)}, "worker": {"pid": 21, "request": 1}}
        for row, activates in ((active, True), ({**active, "stage": "prepared"}, False),
                               ({**active, "confirmed": {"project": "/wrong/A"}}, False)):
            with self.subTest(row=row):
                owner = self.owner()
                owner.data, owner.output = {"scene_project": project}, "winit"
                owner.apply, owner.wait = mock.Mock(), mock.Mock(return_value=row)
                def stop_at_qualification():
                    self.assertTrue(owner.initial_activation_confirmed)
                    raise probe.Unknown("control stopped before qualification")
                owner.positive_owner = mock.Mock(side_effect=stop_at_qualification)
                owner.capture = mock.Mock()
                error = probe.Unknown if activates else RuntimeError
                reason = "control stopped" if activates else "actual submitted"
                with self.assertRaisesRegex(error, reason):
                    owner.exercise()
                self.assertEqual(owner.initial_activation_confirmed, activates)
                self.assertEqual(owner.positive_owner.call_count, int(activates))
                owner.capture.assert_not_called()

    def test_post_ACTIVE_cork_resets_stability_without_extending_original_five_second_deadline(self):
        for remains_pending in (False, True):
            with self.subTest(remains_pending=remains_pending):
                owner = self.owner(active=True)
                owner.deadline = 125.
                owner.event = mock.Mock()
                now, iteration = [100.], [0]
                owner.tick = mock.Mock()
                def observe():
                    iteration[0] += 1
                    # A tick-only corked observation interrupts the first
                    # uncorked window; the direct census cannot erase it.
                    if iteration[0] == 3:
                        owner.acquisition_pending_observed = True
                    corked = remains_pending or iteration[0] == 1
                    return [{**native_stream(), "corked": corked}], {"20": {"fd": "4"}}
                owner.observe_audio = mock.Mock(side_effect=observe)
                def sleep(_):
                    now[0] += .1
                with mock.patch.object(probe.time, "monotonic", side_effect=lambda: now[0]), \
                        mock.patch.object(probe.time, "sleep", side_effect=sleep):
                    if remains_pending:
                        with self.assertRaisesRegex(probe.Unknown, "not stable for250ms"):
                            owner.positive_owner()
                        self.assertFalse(owner.native_owner_qualified)
                        owner.event.assert_not_called()
                        self.assertLess(now[0], 105.11)
                    else:
                        owner.positive_owner()
                        self.assertTrue(owner.native_owner_qualified)
                        self.assertGreater(now[0], 100.59)
                        owner.event.assert_called_once()
                self.assertEqual(owner.deadline, 125.)
                self.assertFalse(owner.ordinary_stop_requested)
        owner = self.owner(active=True)
        owner.deadline, owner.event, owner.tick = 125., mock.Mock(), mock.Mock()
        now = [100.]
        def delayed_census():
            now[0] += 2.6
            return [native_stream()], {"20": {"fd": "4"}}
        owner.observe_audio = mock.Mock(side_effect=delayed_census)
        with mock.patch.object(probe.time, "monotonic", side_effect=lambda: now[0]), \
                mock.patch.object(probe.time, "sleep", side_effect=lambda _: None):
            with self.assertRaisesRegex(probe.Unknown, "not stable for250ms"):
                owner.positive_owner()
        self.assertFalse(owner.native_owner_qualified)
        owner.event.assert_not_called()
        self.assertEqual(owner.deadline, 125.)

    def test_first_qualified_owner_never_falls_back_to_provisional_after_cork_or_absence(self):
        owner = self.owner(active=True, qualified=True)
        # Even an accidentally false activation flag cannot weaken the strict
        # native_format boundary once live ownership was qualified.
        owner.initial_activation_confirmed = False
        with self.census(owner, [{**native_stream(), "corked": True}]) as observe:
            with self.assertRaisesRegex(probe.Unknown, "uncorked"):
                observe()
        self.assertTrue(owner.native_owner_qualified)
        with self.census(owner, [], witness=False) as observe:
            observe()
        fault = owner.native_acquisition_fault
        self.assertIsInstance(fault, str)
        with self.census(owner, [native_stream()]) as observe:
            observe()
        self.assertEqual(owner.native_acquisition_fault, fault)
        with self.assertRaises(probe.Unknown):
            owner.observer_checkpoint(require_arm=True)
        self.assertTrue(owner.native_owner_qualified)


class BSendSchedulingControls(unittest.TestCase):
    def owner(self):
        owner = EstablishedOwnerControls.owner(self)
        owner.arm0, owner.deadline, owner.arm_live = 100., 125., True
        owner.interrupts, owner.pipe = mock.Mock(), 3
        owner.lease_identity = {"token": "wlr-test", "dev": 1, "ino": 2, "fd": "4"}
        owner.stream_identity = {"index": 10, "client": 12, "sink": 8, "pid": 20}
        owner.last_native_check = {"at": 104., "lease": owner.lease_identity,
                                   "stream": owner.stream_identity}
        owner.last_observer_route_check = {"at": 104., "identity": identity()}
        owner.observer_checkpoint = mock.Mock(return_value={"identity": identity()})
        owner.capture_loss_status = mock.Mock()
        owner.result["events"] = []
        return owner

    @contextlib.contextmanager
    def local(self, owner, now):
        with mock.patch.object(probe.time, "monotonic", side_effect=lambda: now[0]), \
                mock.patch.object(probe.manager, "live", return_value=True), \
                mock.patch.object(probe.select, "select", return_value=([], [], [])), \
                mock.patch.object(probe, "exact_lease", return_value=owner.lease_identity) as lease, \
                mock.patch.object(probe, "inventory", side_effect=AssertionError("blocking external inventory")) as inventory:
            yield lease, inventory

    def test_fresh_proofs_reused_without_blocking_inventory_and_without_restamping_authority(self):
        owner, now = self.owner(), [104.01]
        with self.local(owner, now) as (lease, inventory):
            owner.b_send_checkpoint()
            now[0] = 104.04
            owner.b_send_checkpoint()
        self.assertEqual(lease.call_count, 2)
        inventory.assert_not_called()
        self.assertEqual(owner.last_native_check["at"], 104.)
        self.assertEqual(owner.last_observer_route_check["at"], 104.)
        owner.observer_checkpoint.assert_called_with(require_arm=True, reuse_recent_route=True)

    def test_delayed_census_stale_future_or_changed_native_proof_refuses_before_B(self):
        for kind in ("native", "route", "future", "changed"):
            with self.subTest(kind=kind):
                owner, now = self.owner(), [104.01]
                if kind == "native":
                    owner.last_native_check["at"] = 103.9
                    owner.result["last_native_census_timing"] = {
                        "leases_completed": 103.9, "inventory_completed": 104., "verified_at": 104.01}
                elif kind == "route":
                    owner.last_observer_route_check["at"] = 103.9
                elif kind == "future":
                    owner.last_native_check["at"] = 104.02
                else:
                    owner.last_native_check["stream"] = {**owner.stream_identity, "client": 999}
                with self.local(owner, now), self.assertRaisesRegex(probe.Unknown, "not fresh"):
                    owner.b_send_checkpoint()
                owner.observer_checkpoint.assert_not_called()
                self.assertIsNone(owner.native_acquisition_fault)
        owner, now = self.owner(), [103.98]
        owner.stream_identity = None
        def slow_query(*unused):
            now[0] += .06
            return [native_stream()]
        with self.local(owner, now) as (_, inventory):
            inventory.side_effect = slow_query
            owner.observe_audio()
            self.assertEqual(owner.last_native_check["at"], 103.98)
            self.assertGreater(owner.result["last_native_census_timing"]["inventory_completed"], 104.03)
            with self.assertRaisesRegex(probe.Unknown, "not fresh"):
                owner.require_b_freshness()

    def test_current_lease_loss_is_sticky_and_changed_lease_or_renderer_lease_refuses(self):
        for change in ("lost", "changed", "renderer"):
            with self.subTest(change=change):
                owner, now = self.owner(), [104.01]
                if change == "renderer":
                    owner.worker_pins = {(21, 1): ({"pid": 21}, 43)}
                with self.local(owner, now) as (lease, _), \
                        mock.patch.object(probe, "renderer_has_lease", return_value=change == "renderer"):
                    if change == "lost":
                        lease.return_value = None
                    elif change == "changed":
                        lease.return_value = {**owner.lease_identity, "ino": 999}
                    with self.assertRaises(probe.Unknown):
                        owner.b_send_checkpoint()
                if change == "lost":
                    self.assertIsInstance(owner.native_acquisition_fault, str)
                    owner.capture_loss_status.assert_called_once()
                owner.observer_checkpoint.assert_not_called()

    def test_local_RAW_work_crossing_freshness_bound_refuses_without_new_budget(self):
        owner, now = self.owner(), [104.01]
        def slow_metadata(**unused):
            now[0] += .06
        owner.observer_checkpoint.side_effect = slow_metadata
        with self.local(owner, now), self.assertRaisesRegex(probe.Unknown, "not fresh"):
            owner.b_send_checkpoint()
        self.assertEqual(owner.deadline, 125.)
        self.assertEqual(owner.arm0, 100.)
        self.assertEqual(owner.last_native_check["at"], 104.)
        # The socket point can still be inside4..4.05 while the earlier proof
        # has expired. The final write fence must independently refuse that.
        _, connection, failure = BSocketTimingControls.attempt(self, connect_delay=.02, proof_at=103.97)
        self.assertIsInstance(failure, probe.Unknown)
        self.assertEqual(connection.sent, [])

    def test_route_reuse_still_checks_current_RAW_identity_faults_and_fifty_ms_age(self):
        owner, now = self.owner(), [104.01]
        owner.observer_child = mock.Mock(pid=30)
        owner.observer_child.poll.return_value = None
        owner.observer_pin = ({"pid": 30}, 44)
        owner.data, owner.sink, owner.source_index = {"source_binding": "b" * 64}, "owned", 7
        armed = {"identity": identity()}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ("monitor.jsonl", "observer.log"):
                (root / name).write_bytes(b"")
            owner.args = probe.argparse.Namespace(output=root)
            with self.local(owner, now) as (_, inventory), \
                    mock.patch.object(probe, "complete_rows", return_value=[]), \
                    mock.patch.object(probe, "ready", return_value=armed) as ready:
                def checkpoint():
                    return probe.PersistentProbe.observer_checkpoint(owner, require_arm=True, reuse_recent_route=True)
                self.assertEqual(checkpoint(), armed)
                ready.return_value = {"identity": {**identity(), "source_output": 999}}
                with self.assertRaisesRegex(probe.Unknown, "stale/changed"):
                    checkpoint()
                ready.return_value = armed
                owner.last_observer_route_check["at"] = 103.9
                with self.assertRaisesRegex(probe.Unknown, "stale/changed"):
                    checkpoint()
                owner.last_observer_route_check["at"] = 104.
                ready.side_effect = probe.Unknown("injected sticky RAW fault")
                with self.assertRaisesRegex(probe.Unknown, "sticky RAW fault"):
                    checkpoint()
                inventory.assert_not_called()
                ready.side_effect = None
                now[0] = 103.98
                def slow_route_query(*unused):
                    now[0] += .06
                    return [{"index": identity()["source_output"], "source": 7,
                             "properties": {"application.process.id": "30"}}]
                inventory.side_effect = slow_route_query
                owner.observer_route(armed)
                self.assertEqual(owner.last_observer_route_check["at"], 103.98)
                self.assertGreater(owner.result["last_observer_route_timing"]["verified_at"], 104.03)
                with self.assertRaisesRegex(probe.Unknown, "stale/changed"):
                    checkpoint()

    def test_critical_native_query_or_clock_overshoot_is_attributed_and_B_never_sent(self):
        for delayed_native_query in (True, False):
            with self.subTest(delayed_native_query=delayed_native_query):
                owner, now = self.owner(), [103.99]
                owner.state, owner.output = Path("/owned/state"), "winit"
                owner.data = {"peer_scene": Path("/first-party/B")}
                owner.assignment = mock.Mock(return_value={"project": "/first-party/B"})
                owner.tick = mock.Mock(side_effect=AssertionError("full tick in final50ms"))
                owner.b_liveness_checkpoint = mock.Mock()
                def observe():
                    query_began = now[0]
                    if delayed_native_query:
                        now[0] += .22
                    owner.last_native_check["at"] = query_began
                    owner.last_observer_route_check["at"] = now[0]
                owner.observe_audio = mock.Mock(side_effect=observe)
                def sleep(_):
                    if not delayed_native_query:
                        now[0] += .08
                with self.local(owner, now), \
                        mock.patch.object(probe.time, "sleep", side_effect=sleep), \
                        mock.patch.object(probe.socket, "socket") as socket:
                    with self.assertRaises(probe.Unknown):
                        owner.wait_b_command_point()
                        owner.apply_b()
                    connection = socket.return_value.__enter__.return_value
                    connection.connect.assert_not_called()
                    connection.sendall.assert_not_called()
                owner.tick.assert_not_called()
                timing = owner.result["B_wait_timing"]
                self.assertEqual(timing["service"], "critical validation")
                if delayed_native_query:
                    self.assertGreater(timing["tick_completed"] - timing["iteration_began"], .21)
                else:
                    self.assertLessEqual(timing["sleep_requested_seconds"], .01)
                    self.assertGreater(timing["sleep_completed"] - timing["sleep_began"], .07)
                self.assertGreater(timing["completed"], 104.05)
                self.assertEqual(owner.arm0, 100.)
                self.assertEqual(owner.deadline, 125.)


class BCriticalWaitControls(unittest.TestCase):
    def owner(self):
        owner = BSendSchedulingControls.owner(self)
        owner.b_bookkeeping_deferred = False
        owner.children, owner.tracked, owner.scopes = [], {51: ("held-pidfd", {"pid": 51})}, {}
        owner.manager, owner.manager_descendants = mock.Mock(pid=20), {51}
        return owner

    @contextlib.contextmanager
    def discoveries(self):
        with mock.patch.object(probe.safe, "remember_descendants") as descendants, \
                mock.patch.object(probe.safe, "remember_scopes") as scopes, \
                mock.patch.object(probe.safe, "descendants", return_value={52: {"pid": 52}}) as manager:
            yield descendants, scopes, manager

    def validation(self, owner, now):
        def observe():
            owner.last_native_check["at"] = now[0]
            now[0] += .008098411
        def route(**unused):
            owner.last_observer_route_check["at"] = now[0]
            now[0] += .005272945
            return {"identity": identity()}
        owner.observe_audio = mock.Mock(side_effect=observe)
        owner.observer_checkpoint = mock.Mock(side_effect=route)

    def test_observed_83ms_tick_at_8_783ms_before_target_is_skipped_with_all_validation_and_owners_retained(self):
        owner, now = self.owner(), [104. - .008782669]
        self.validation(owner, now)
        def full_tick():
            now[0] += .083185
        owner.tick = mock.Mock(side_effect=full_tick)
        held = dict(owner.tracked)
        protected = (101, 102, 103, 104, 105)
        with BSendSchedulingControls.local(self, owner, now), self.discoveries() as calls, \
                mock.patch.object(probe.safe, "PROTECTED", protected), \
                mock.patch.object(probe.time, "sleep", side_effect=lambda delay: now.__setitem__(0, now[0] + delay)):
            def send():
                self.assertTrue(104. <= now[0] < 104.05)
                owner.require_b_freshness()
                for call in calls:
                    call.assert_not_called()
                self.assertEqual(owner.tracked, held)
                self.assertEqual(probe.safe.PROTECTED, protected)
                return {"ok": True}
            owner.apply_b = mock.Mock(side_effect=send)
            self.assertEqual(owner.apply_b_at_fixed_point(), {"ok": True})
            self.assertEqual(probe.safe.PROTECTED, protected)
            for call in calls:
                call.assert_called_once()
        owner.tick.assert_not_called()
        owner.observe_audio.assert_called_once()
        owner.observer_checkpoint.assert_called_once_with(require_arm=True)
        self.assertFalse(owner.b_bookkeeping_deferred)
        self.assertEqual(owner.tracked, held)
        self.assertEqual(owner.manager_descendants, {51, 52})
        self.assertEqual(owner.result["B_wait_timing"]["service"], "critical validation")

    def test_outside_final_fifty_ms_still_uses_full_tick_then_restores_deferred_discoveries(self):
        owner, now = self.owner(), [103.94]
        self.validation(owner, now)
        def full_tick():
            self.assertLess(now[0], 103.95)
            now[0] += .01
            owner.observe_audio()
        owner.tick = mock.Mock(side_effect=full_tick)
        owner.apply_b = mock.Mock(return_value={"ok": True})
        with BSendSchedulingControls.local(self, owner, now), self.discoveries() as calls, \
                mock.patch.object(probe.time, "sleep", side_effect=lambda delay: now.__setitem__(0, now[0] + delay)):
            owner.apply_b_at_fixed_point()
            for call in calls:
                call.assert_called_once()
        owner.tick.assert_called_once()
        self.assertGreaterEqual(owner.observe_audio.call_count, 2)
        self.assertFalse(owner.b_bookkeeping_deferred)
        self.assertLess(now[0], 104.05)

    def test_critical_interrupt_manager_native_RAW_stale_and_deadline_failures_refuse_B_and_flush_before_cleanup(self):
        for fault in ("interrupt", "manager", "native", "RAW", "stale", "deadline"):
            with self.subTest(fault=fault):
                owner, now = self.owner(), [103.99]
                self.validation(owner, now)
                owner.tick = mock.Mock(side_effect=AssertionError("full tick in final50ms"))
                owner.apply_b = mock.Mock()
                if fault == "interrupt":
                    owner.interrupts.checkpoint.side_effect = InterruptedError("injected current stop")
                elif fault == "RAW":
                    owner.observer_checkpoint.side_effect = probe.Unknown("injected RAW fault")
                elif fault == "stale":
                    owner.observe_audio.side_effect = lambda: owner.last_native_check.update(at=103.8)
                elif fault == "deadline":
                    owner.deadline = 103.98
                with BSendSchedulingControls.local(self, owner, now) as (lease, inventory), \
                        self.discoveries() as calls, \
                        mock.patch.object(probe.manager, "live", return_value=fault != "manager"):
                    if fault == "native":
                        lease.return_value = None
                        inventory.side_effect, inventory.return_value = None, []
                        owner.observe_audio.side_effect = lambda: probe.PersistentProbe.observe_audio(owner)
                    error = InterruptedError if fault == "interrupt" else probe.Unknown
                    with self.assertRaises(error):
                        owner.apply_b_at_fixed_point()
                    for call in calls:
                        call.assert_called_once()
                owner.apply_b.assert_not_called()
                owner.tick.assert_not_called()
                self.assertFalse(owner.b_bookkeeping_deferred)
                self.assertTrue(owner.result["B_bookkeeping_refresh"]["preserve_primary_failure"])
                if fault == "native":
                    self.assertIsInstance(owner.native_acquisition_fault, str)
                    owner.capture_loss_status.assert_called_once()

    def test_flush_attempts_all_three_operations_and_preserves_primary_or_refuses_success_when_discovery_fails(self):
        for primary_failure in (True, False):
            with self.subTest(primary_failure=primary_failure):
                owner, now = self.owner(), [104.01]
                owner.b_bookkeeping_deferred = True
                primary = probe.Unknown("original B failure")
                owner.wait_b_command_point = mock.Mock(side_effect=primary if primary_failure else None)
                owner.apply_b = mock.Mock(return_value={"ok": True})
                with BSendSchedulingControls.local(self, owner, now), self.discoveries() as calls:
                    calls[0].side_effect = OSError("x" * 3000)
                    calls[1].side_effect = ValueError("injected scopes discovery failure")
                    with self.assertRaises(probe.Unknown) as caught:
                        owner.apply_b_at_fixed_point()
                    if primary_failure:
                        self.assertIs(caught.exception, primary)
                        owner.apply_b.assert_not_called()
                    else:
                        self.assertIn("bookkeeping failed", str(caught.exception))
                        owner.apply_b.assert_called_once()
                    for call in calls:
                        call.assert_called_once()
                report = owner.result["B_bookkeeping_refresh"]
                self.assertEqual([row["operation"] for row in report["errors"]], ["descendants", "scopes"])
                self.assertTrue(all(len(row["error"]) <= 1024 for row in report["errors"]))
                self.assertEqual(owner.manager_descendants, {51, 52})
                self.assertTrue(owner.b_bookkeeping_deferred)


if __name__ == "__main__":
    unittest.main()
