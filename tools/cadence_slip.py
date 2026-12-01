#!/usr/bin/env python3
"""Usage: tools/cadence_slip.py PROBE_LOG FPS (a log of tools/cadence_pacing.py).

Grid slip of an exact-cap run: start_k - k*step against its running floor.

The grid never runs ahead; a re-anchor shows as a permanent rise of the slip.
Reports the total slip, how much of it came at frames whose start gap was a
long (>= 4 steps) gap (output stall / long frame), and how many rises of more
than half a period there were otherwise.
"""
import sys
sys.path.insert(0, str(__import__('pathlib').Path(__file__).resolve().parent))
import cadence_pacing as c

path, fps = sys.argv[1], float(sys.argv[2])
base, presents, fbs, cbs, stalls, counters, disc = c.parse(path)
step = 1e6 / fps  # µs
ks = sorted(presents)[100:]
P = next(iter(fbs.values()))[2] / 1e3
slip_total = slip_long = 0.0
rises = 0
rise_sizes = []
for_cum = []
start0 = presents[ks[0]][0]
for i, k in enumerate(ks):
    for_cum.append(presents[k][0] - start0 - i * step)
# Permanent slip = rise of the suffix minimum.
suffix_min = for_cum[:]
for i in range(len(suffix_min) - 2, -1, -1):
    suffix_min[i] = min(suffix_min[i], suffix_min[i + 1])
for i in range(1, len(ks)):
    rise = suffix_min[i] - suffix_min[i - 1]
    if rise > 0:
        gap = presents[ks[i]][0] - presents[ks[i - 1]][0]
        if gap >= 4 * step:
            slip_long += rise
        elif rise > P / 2:
            rises += 1
            rise_sizes.append(rise / 1e3)
        slip_total += rise
span_s = (presents[ks[-1]][0] - start0) / 1e6
print(f"{path.split('/')[-2]}: span {span_s:.1f} s, permanent slip {slip_total/1e3:.1f} ms "
      f"({100*slip_total/1e6/span_s:.2f} % of time), at long gaps {slip_long/1e3:.1f} ms, "
      f"other rises > P/2: {rises} (median {sorted(rise_sizes)[len(rise_sizes)//2] if rise_sizes else 0:.2f} ms)")
