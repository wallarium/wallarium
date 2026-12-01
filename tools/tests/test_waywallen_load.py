"""Synthetic fixtures for the night harness. They never launch a player."""

from argparse import Namespace
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS / "waywallen_ab"))

import live
import load
from measure import read_drm_memory


class NightLoadTests(unittest.TestCase):
    def test_presented_uses_output_and_full_seconds(self):
        trace = [
            (False, 'wl_output#4.name("HDMI-A-1")'),
            (False, 'wl_output@5.name("eDP-1")'),
            (False, 'wp_presentation_feedback#10.sync_output(wl_output#4)'),
            (True, 'wp_presentation_feedback#10.presented(0, 4294967295, 990000000, 0, 0, 0, 0)'),
            (True, 'wp_presentation_feedback@20.sync_output(wl_output@5)'),
            (True, 'wp_presentation_feedback@20.presented(1, 0, 0, 0, 0, 0, 0)'),
            (True, 'wp_presentation_feedback#10.sync_output(wl_output#4)'),
            (True, 'wp_presentation_feedback#10.presented(1, 0, 10000000, 0, 0, 0, 0)'),
            (True, 'wp_presentation_feedback@20.sync_output(wl_output@5)'),
            (True, 'wp_presentation_feedback@20.presented(1, 0, 50000000, 0, 0, 0, 0)'),
        ]
        base = (1 << 32) * 10**9
        times = load.PRESENTATION.presented_timestamps(trace)
        self.assertEqual(times["HDMI-A-1"], [base - 10_000_000, base + 10_000_000])
        self.assertEqual(times["eDP-1"], [base, base + 50_000_000])
        self.assertEqual(load.CADENCE.interval_stats(times["HDMI-A-1"], 30)["p50_ms"], 20)

    def test_misses_are_strictly_over_one_and_half_periods(self):
        stats = load.CADENCE.interval_stats([0, 49_999_999, 99_999_999, 150_000_000], 30)
        self.assertEqual(stats["misses"], 1)
        self.assertEqual(stats["p50_ms"], 50)
        self.assertAlmostEqual(stats["p99_ms"], 50.000001)

    def test_waywallen_commit_intervals_and_empty_commits(self):
        prefix = (
            'display-layer-shell: [15:10:00.000000] wl_output#11.name("HDMI-A-1")\n'
            'display-layer-shell: [15:10:00.000000] wl_output#12.name("eDP-1")\n'
            'display-layer-shell: [15:10:00.000000] -> shell#3.get_layer_surface(new id layer#4, wl_surface#14, wl_output#11, 0, "waywallen")\n'
            'display-layer-shell: [15:10:00.000000] -> shell#3.get_layer_surface(new id layer#5, wl_surface#18, wl_output#12, 0, "waywallen")\n'
            'display-layer-shell: [15:10:00.000100] -> wl_surface#14.attach(wl_buffer#20, 0, 0)\n'
        )
        window = (
            'display-layer-shell: [15:10:00.010000] -> wl_surface#14.commit()\n'
            'display-layer-shell: [15:10:00.011000] -> wl_surface#14.attach(nil, 0, 0)\n'
            'display-layer-shell: [15:10:00.012000] -> wl_surface#14.commit()\n'
            'display-layer-shell: [15:10:00.013000] -> wl_surface#18.attach(object#27, 0, 0)\n'
            'display-layer-shell: [15:10:00.014000] -> wl_surface#18.commit()\n'
            'display-layer-shell: [15:10:00.059000] -> wl_surface#14.attach(wl_buffer#21, 0, 0)\n'
            'display-layer-shell: [15:10:00.061000] -> wl_surface#14.commit()\n'
            '[15:10:00.080000] -> wl_surface#14.commit()\n'
        )
        with TemporaryDirectory() as tmp:
            trace = Path(tmp) / "trace.log"
            trace.write_text(prefix + window, encoding="utf-8")
            out, ambiguous = load.CADENCE.output_cadence(
                trace, [len(prefix), len(prefix + window)], 1, 30, waywallen=True)
        self.assertEqual(ambiguous, [])
        hdmi = out["HDMI-A-1"]
        self.assertEqual(hdmi["buffers_per_second"], 1)
        self.assertEqual(hdmi["commits_per_second"], 3)
        self.assertAlmostEqual(hdmi["empty_commit_pct"], 100 / 3)
        self.assertEqual(hdmi["p50_ms"], 51)
        self.assertEqual(hdmi["p95_ms"], 51)
        self.assertEqual(hdmi["stddev_ms"], 0)
        self.assertEqual(hdmi["misses"], 1)
        self.assertEqual(out["eDP-1"]["buffers_per_second"], 1)

    def test_drm_memory_deduplicates_fds_and_processes(self):
        first = "drm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-total-local:\t18 KiB\n"
        second = ("drm-client-id:\t8\ndrm-pdev:\t0000:00:02.0\n"
                  "drm-total-local:\t1 MiB\ndrm-resident-local:\t0\n")
        sample = {
            "1": {"gpu_memory_kib": read_drm_memory([first, first, second])},
            "2": {"gpu_memory_kib": read_drm_memory([first.replace("18", "22")])},
            "3": {"gpu_memory_kib": read_drm_memory([first.replace("00:02.0", "02:00.0")
                                                        + "drm-resident-system:\t5 KiB\n"])},
        }
        self.assertEqual(live.gpu_memory_totals(sample),
                         {"drm-total-local": 1064, "drm-resident-local": 0, "drm-resident-system": 5})
        result = live.gpu_memory_summary([sample, {"1": sample["1"]}])
        # Second sample: client 7 (18) + client 8 (1024 KiB); resident only 0.
        self.assertEqual(result["total"], {"median": 1053, "peak": 1064})
        self.assertEqual(result["resident"], {"median": 2.5, "peak": 5})

    def test_baseline_uses_last_video_table_and_russian_numbers(self):
        body = """
## Scene (1)
| Сторона | CPU, % ядра | RSS, МиБ |
|---|---:|---:|
| H A1 | ≥ 3,40 | 22,10 |
| H A2 | 4,60 | 25,90 |

## Video (1214148605)
| Сторона | CPU, % ядра | GPU Render, % |
|---|---:|---:|
| H A1 | 2,00 | 6,00 |
| H A2 | 6,00 | 8,00 |

### Повтор Video
| Сторона | CPU, % ядра | GPU Video, % | Niri GPU Render, % |
|---|---:|---:|---:|
| H A1 | ≥72,50 | 0,00 | 3,40 |
| B B1 | 5,00 | 12,00 | 4,80 |
| H A2 | 71,50 | 0,00 | 3,60 |
"""
        baseline = load.parse_baseline(body)
        self.assertEqual(baseline["1"], {"cpu_pct": 4.0, "rss_mib": 24.0})
        self.assertEqual(baseline["1214148605"],
                         {"cpu_pct": 72.0, "gpu_video_pct": 0.0, "niri_gpu_render_pct": 3.5})

    def test_ratio_is_missing_when_divisor_is_zero_or_input_absent(self):
        self.assertIsNone(load.ratio(5, 0))
        self.assertIsNone(load.ratio(None, 4))
        self.assertIsNone(load.ratio(2, None))
        self.assertEqual(load.ratio(0, 4), 0)
        self.assertEqual(load.ratio(4, 2), 2)

    def test_report_only_handles_legacy_absent_and_relocated_traces(self):
        trace = (
            'wl_output#4.name("HDMI-A-1")\n'
            'wp_presentation_feedback#5.sync_output(wl_output#4)\n'
            'wp_presentation_feedback#5.presented(0, 7000, 178139000, 0, 0, 0, 0)\n'
        )
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            source, out = root / "source", root / "report"
            source.mkdir()
            (source / "A1-wayland.log").write_text(trace, encoding="utf-8")
            raw = {"elapsed_s": 10, "warmup_s": 3, "summary": {"player": {"median_rss_mib": 20}},
                   "wayland_trace": {"path": str(root / "old" / "A1-wayland.log"),
                                     "offsets": [0, len(trace)]}}
            (source / "A1.json").write_text(json.dumps(raw), encoding="utf-8")
            raw["wayland_trace"] = None
            (source / "B1.json").write_text(json.dumps(raw), encoding="utf-8")
            self.assertEqual(load.report_only(Namespace(report_only=source, out=out, id="1888636115"), {}), 0)
            a1, b1 = map(json.loads, (out / "rows.jsonl").read_text(encoding="utf-8").splitlines())
            self.assertEqual(a1["cadence"]["HDMI-A-1"]["presented_per_second"], .1)
            self.assertEqual(b1["cadence"], {})
            self.assertIsNone(b1["peak_rss_mib"])
            self.assertFalse((source / "report.md").exists())
            self.assertIn("Abstract Landscape", (out / "report.md").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
