"""CPU-only strict audio census and unchanged known-tone oracle controls."""
import copy
import os
import signal
import select
import tempfile
import time
import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import manager_audio_probe as probe
from audio_continuity_probe import EXPECTED_RMS


def stream(pid="11", group="wlr-exact"):
    return {"index":1,"sink":7,"properties":{"application.process.id":pid,"wallarium.group":group}}


def oracle_rows(count=35):
    rows = []
    for sequence in range(1, count+1):
        elapsed = 100_000_000 + sequence * 42_666_667
        captured = 1_000_000_000 + elapsed
        monotonic = 10_000_000_000 + elapsed
        left, right = [0.] * 64, [0.] * 64
        left[33], right[46] = .5, .25
        rows.append({"event":"spectrum","now_unix_ns":captured+1_000_000,
            "captured_unix_ns_estimate":captured,"capture_age_ms":1.,
            "captured_at_monotonic":f"Instant {{ tv_sec: {monotonic//1_000_000_000}, tv_nsec: {monotonic%1_000_000_000} }}",
            "sequence":sequence,"generation":1,"state":"Fresh", "rms":list(EXPECTED_RMS),
            "left":left,"right":right})
    boundaries = [{"event":"start","wall_unix_ns":1_000_000_000},
                  {"event":"stop_request","wall_unix_ns":rows[-1]["captured_unix_ns_estimate"]+10_000_000}]
    return rows,boundaries


class AudioEvidenceTests(unittest.TestCase):
    def test_unique_exact_group_native_stream_and_lease_accepted(self):
        self.assertEqual(probe.census([stream()],7,{"11"},{"11":"wlr-exact"},"wlr-exact"),[stream()])
        self.assertEqual(probe.census([],7,{"11"},{"11":None},"wlr-exact"),[])

    def test_foreign_stream_wrong_group_dual_stream_or_dual_lease_refused(self):
        for streams,leases in [([stream("12")],{"11":"wlr-exact"}),
                               ([stream(group="wrong")],{"11":"wlr-exact"}),
                               ([stream(),stream()],{"11":"wlr-exact"}),
                               ([stream()],{"11":"wlr-exact","12":"wlr-exact"})]:
            with self.subTest(streams=streams,leases=leases),self.assertRaises(RuntimeError):
                probe.census(streams,7,{"11"},leases,"wlr-exact")

    def test_new_confirmation_cannot_replace_old_actual_exit(self):
        row = {"stage":probe.manager.ACTIVE,"confirmed":{"project":"/scene-b"},
               "desired":{"project":"/scene-b"},"worker":{"pid":12}}
        with self.assertRaisesRegex(RuntimeError,"old worker exit"):
            probe.handoff_retired(False,row,Path("/scene-b"))
        probe.handoff_retired(True,row,Path("/scene-b"))

    def test_unchanged_oracle_scores_handoff_energy_deficit_and_missing_window(self):
        rows,boundaries = oracle_rows()
        clean = probe.analyze(rows,boundaries)
        self.assertEqual(clean["status"],"NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN",clean)
        gap = copy.deepcopy(rows)
        gap[24]["rms"] = [0.,0.]
        self.assertEqual(probe.analyze(gap,boundaries)["status"],"FLAG")
        missing = rows[:24]+rows[25:]
        self.assertEqual(probe.analyze(missing,boundaries)["status"],"UNKNOWN")

    def test_tone_ready_only_after_handoff_cannot_hide_transition_as_startup(self):
        rows,boundaries = oracle_rows(70)
        for row in rows[:25]:
            row["rms"] = [0.,0.]
        handoff = rows[25]["captured_unix_ns_estimate"]
        final = probe.analyze(rows,boundaries)
        self.assertEqual(final["status"],"NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN",final)
        with self.assertRaisesRegex(RuntimeError,"before the actual handoff"):
            probe.require_pcm_before_handoff(final,handoff)
        prefix = probe.analyze(rows[:25],[boundaries[0],{"event":"stop_request","wall_unix_ns":handoff}])
        with self.assertRaisesRegex(RuntimeError,"before the actual handoff"):
            probe.require_pcm_before_handoff(prefix,handoff)

    @unittest.skipUnless(hasattr(os,"fork") and hasattr(os,"pidfd_open"),"Linux fork/pidfd required")
    def test_parent_only_signal_closes_liveness_and_reaps_cooperative_cpu_child(self):
        read_fd,write_fd = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.close(write_fd)
            data = os.read(read_fd,1)
            os.close(read_fd)
            os._exit(0 if data == b"" else 3)
        os.close(read_fd)
        fd = os.pidfd_open(pid)
        try:
            record = probe.safe.identity(pid)
            interrupts = probe.manager.Interrupts()
            interrupts.handle(signal.SIGTERM,None)
            interrupts.handle(signal.SIGTERM,None) # repeated signal stays record-only
            began = time.monotonic()
            with tempfile.TemporaryDirectory() as directory:
                transferred = write_fd
                write_fd = None # wait_parent takes sole ownership even on error
                result = probe.wait_parent(pid,record,transferred,125,Path(directory)/"registry.json",interrupts)
            self.assertEqual(result,1,"interrupted run cannot pass even after clean child exit")
            self.assertLess(time.monotonic()-began,2,"must not wait normal125s envelope")
            self.assertTrue(select.select([fd],[],[],0)[0],"actual child exit required")
        finally:
            if write_fd is not None:
                os.close(write_fd)
            if not select.select([fd],[],[],0)[0]:
                signal.pidfd_send_signal(fd,signal.SIGKILL)
                until = time.monotonic()+2
                while time.monotonic()<until:
                    if os.waitpid(pid,os.WNOHANG)[0]:break
                    time.sleep(.01)
            os.close(fd)

    def test_owned_off_sink_stream_refused_while_unrelated_external_client_allowed(self):
        off_sink = {**stream(),"sink":8}
        with self.assertRaisesRegex(RuntimeError,"outside the private sink"):
            probe.census([stream(),off_sink],7,{"11"},{"11":"wlr-exact"},"wlr-exact",{"11"})
        unrelated = {**stream("99"),"sink":8}
        self.assertEqual(probe.census([stream(),unrelated],7,{"11"},{"11":"wlr-exact"},"wlr-exact",{"11"}),[stream()])

    def test_valid_prefix_then_actual_handoff_gap_is_continuity_flag_not_readiness_failure(self):
        rows,boundaries = oracle_rows(70)
        handoff = rows[24]["captured_unix_ns_estimate"]
        for row in rows[26:40]:
            row["rms"] = [0.,0.]
        final = probe.analyze(rows,boundaries)
        self.assertEqual(final["status"],"FLAG")
        probe.require_pcm_before_handoff(final,handoff)
        with self.assertRaisesRegex(RuntimeError,"continuity is FLAG"):
            probe.require_continuity(final)


if __name__ == "__main__":
    unittest.main()
