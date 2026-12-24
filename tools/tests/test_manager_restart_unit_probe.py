"""Pure controls of the restart probe: release unit properties, no systemd."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import manager_restart_unit_probe as probe


class ReleaseUnitControls(unittest.TestCase):
    def test_release_unit_restarts_on_failure_within_a_start_limit(self):
        text = probe.UNIT_FILE.read_text()
        properties = dict(probe.release_properties(text))
        self.assertEqual(properties["Restart"], "on-failure")
        self.assertEqual(properties["RestartSec"], "2")
        self.assertEqual(properties["StartLimitIntervalSec"], "60")
        self.assertEqual(properties["StartLimitBurst"], "5")
        # A schema refusal (decision `packaging/schema-refusal-exit-78`) is not restarted.
        self.assertEqual(properties["RestartPreventExitStatus"], "78")
        self.assertEqual(properties["KillMode"], "control-group")
        self.assertEqual(properties["DelegateSubgroup"], "manager")
        # The start limit is a [Unit] setting; in [Service] systemd ignores it.
        unit_section = text.split("[Service]")[0]
        self.assertIn("StartLimitIntervalSec=60", unit_section)
        self.assertIn("StartLimitBurst=5", unit_section)

    def test_start_limit_outside_unit_section_is_refused(self):
        text = probe.UNIT_FILE.read_text()
        moved = text.replace("StartLimitBurst=5\n", "").replace(
            "[Service]\n", "[Service]\nStartLimitBurst=5\n")
        with self.assertRaises(SystemExit):
            probe.release_properties(moved)

    def test_property_named_twice_is_refused(self):
        text = probe.UNIT_FILE.read_text().replace("[Service]\n", "[Service]\nRestart=always\n")
        with self.assertRaises(SystemExit):
            probe.release_properties(text)

    def test_launcher_contract_is_required(self):
        text = probe.UNIT_FILE.read_text().replace(
            "wallarium-session stop", "wallarium-session quiesce")
        with self.assertRaises(SystemExit):
            probe.release_properties(text)

    def test_start_post_is_refused(self):
        text = probe.UNIT_FILE.read_text().replace(
            "ExecStop=", "ExecStartPost=%h/.local/bin/wallarium-session apply\nExecStop=")
        with self.assertRaises(SystemExit):
            probe.release_properties(text)


if __name__ == "__main__":
    unittest.main()
