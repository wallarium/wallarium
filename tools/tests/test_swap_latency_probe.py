"""Pure parts of the wallpaper change latency probe: journal parsing, rows, summary
and the order of the changes. No systemd, no binaries."""
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import swap_latency_probe as probe  # noqa: E402


def latency(request_id, kind="change", first_present=500.0, origin="launch"):
    workers = [{"output": "Virtual-0", "pid": 7, "request": request_id, "origin": origin,
                "spawn_enter": 10.0, "spawn_return": 12.0, "hello": 50.0, "ready": 499.0,
                "first_present": first_present}] if kind == "change" else []
    return "manager-latency " + json.dumps({"request_id": request_id, "kind": kind,
                                            "workers": workers})


def mark(name, t_ms):
    return "load-trace " + json.dumps({"mark": name, "t_ms": t_ms})


class Journal(unittest.TestCase):
    def test_trace_marks_go_to_the_next_change_record(self):
        lines = [mark("main", 0.0), mark("scene-load-end", 90.0), latency(1),
                 "unrelated line", mark("main", 0.0), mark("gpu-end", 400.0), latency(2)]
        changes = probe.parse_journal(lines)
        self.assertEqual([change["latency"]["request_id"] for change in changes], [1, 2])
        self.assertEqual(changes[0]["trace"], {"main": 0.0, "scene-load-end": 90.0})
        self.assertEqual(changes[1]["trace"], {"main": 0.0, "gpu-end": 400.0})

    def test_records_without_workers_are_skipped_and_reset_the_trace(self):
        lines = [mark("main", 0.0), latency(1, kind="status"), mark("gpu-end", 1.0), latency(2)]
        changes = probe.parse_journal(lines)
        self.assertEqual(len(changes), 1)
        self.assertEqual(changes[0]["trace"], {"gpu-end": 1.0})

    def test_phase_spans_are_not_marks(self):
        lines = ['load-trace {"phase":"json","total_ms":3.0}', latency(1)]
        self.assertEqual(probe.parse_journal(lines)[0]["trace"], {})


class Presented(unittest.TestCase):
    def test_waits_for_the_record_and_fails_on_one_without_first_present(self):
        changes = probe.parse_journal([latency(1)])
        self.assertTrue(probe.presented(changes, 0))
        self.assertFalse(probe.presented(changes, 1))
        failed = probe.parse_journal([latency(2, first_present=None)])
        with self.assertRaises(SystemExit):
            probe.presented(failed, 0)


class Rows(unittest.TestCase):
    def test_row_and_summary(self):
        rows = [probe.change_row({"latency": json.loads(latency(n, first_present=fp,
                                                                origin=origin)[16:]),
                                  "trace": {"gpu-end": fp - 100}})
                for n, fp, origin in ((1, 500.0, "launch"), (2, 300.0, "spare"),
                                      (3, 900.0, "spare"))]
        self.assertEqual(rows[0]["first_present"], 500.0)
        self.assertEqual(rows[0]["worker.gpu-end"], 400.0)
        self.assertEqual(rows[1]["origin"], "spare")
        summary = probe.summary(rows)
        self.assertEqual(summary["first_present"], {"median": 500.0, "max": 900.0, "n": 3})
        self.assertEqual(summary["by_origin"]["launch"]["first_present"],
                         {"median": 500.0, "max": 500.0, "n": 1})
        self.assertEqual(summary["by_origin"]["spare"]["first_present"],
                         {"median": 600.0, "max": 900.0, "n": 2})


class Order(unittest.TestCase):
    def test_single_alternates_two_projects(self):
        self.assertEqual(probe.sequence("single", ["a", "b"], 3), ["a", "b", "a", "b"])

    def test_cycle_goes_round(self):
        self.assertEqual(probe.sequence("cycle", ["a", "b", "c"], 4), ["a", "b", "c", "a", "b"])

    def test_scenario_project_counts(self):
        with self.assertRaises(SystemExit):
            probe.sequence("single", ["a", "b", "c"], 2)
        with self.assertRaises(SystemExit):
            probe.sequence("cycle", ["a", "b"], 2)


if __name__ == "__main__":
    unittest.main()
