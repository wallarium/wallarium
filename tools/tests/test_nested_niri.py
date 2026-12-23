"""What the pointer trial takes from nested_niri, without a compositor: the trial itself loads, a
signal only cancels at a checkpoint, and a CEF helper is told from its child processes."""
from pathlib import Path
import signal
import sys
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(TOOLS), str(TOOLS / "pointer_test")]
import native_driver  # noqa: E402
import nested_niri as nested  # noqa: E402


class NestedNiri(unittest.TestCase):
    def test_the_pointer_trial_runs_on_this_supervisor(self):
        self.assertTrue(issubclass(native_driver.PointerProbe, nested.Probe))

    def test_a_signal_fails_the_trial_and_cancels_at_the_next_checkpoint(self):
        interrupts, result = nested.Interrupts(), {"status": "PASS"}
        interrupts.attach(result)
        interrupts.checkpoint()
        interrupts.handle(signal.SIGTERM, None)
        self.assertEqual((result["status"], result["interrupts"]), ("FAIL", [signal.SIGTERM]))
        with self.assertRaises(InterruptedError):
            interrupts.checkpoint()

    def test_the_main_cef_process_is_told_from_its_children(self):
        main = ["wlr-cef-helper", "--wlr-width=1", "--wlr-height=1", "--wlr-scale120=120", "--wlr-epoch=1"]
        self.assertTrue(nested.main_cef_arguments(main))
        for other in ([], main[:-1], [*main, "--type=gpu-process"], [*main, "--caps-bootstrap"], [*main, main[1]]):
            self.assertFalse(nested.main_cef_arguments(other), other)


if __name__ == "__main__":
    unittest.main()
