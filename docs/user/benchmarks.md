# Benchmarks, 2026-12-23 and 2026-12-24

Wallarium NEXT_VERSION, [Waywallen](https://github.com/waywallen/waywallen) 0.7.2 and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) a0ddce5 on one computer: five wallpapers, one monitor and two, and a heavy scene,
DOOM Visualizer.

- [In short](#in-short)
- [How to read the tables](#how-to-read-the-tables)
- [One monitor](#one-monitor-dp-1-niri), two virtual ones with [the same wallpaper](#two-virtual-outputs-the-same-wallpaper-kwin) and with
  [different ones](#two-virtual-outputs-different-wallpapers-kwin)
- [No 60 fps limit](#no-60-fps-limit-dp-1-180-hz), [pace of web pages](#pace-of-web-pages-in-wallarium-dp-1-180-hz)
- [Board power: the build or the evening?](#board-power-the-build-or-the-evening)
- [Stress test: DOOM Visualizer](#stress-test-doom-visualizer)
- [Interfaces](#interfaces-measured-on-2026-12-22)
- [Method](#method)

## In short

One monitor, 60 fps limit. The wallpapers: two scenes (Abstract Landscape, Knight), one 4K video, two web pages (black_clock, Hexagon New).

![The same five wallpapers in three players](../images/comparison.jpg)

<sub>Wallarium on 24 December, the others on the 23rd, on virtual monitors. The moments differ, so the clocks show different times, and Hexagon New draws at random.</sub>

**Wallarium is ahead**

- of Waywallen in start time and memory on all five, and in CPU on the two scenes: 3–4 % of a core against 17–18 %;
- of linux-wallpaperengine in memory and CPU on all four that it shows, and in start time on the scenes and the video;
- in the heavy scene: 55–60 frames a second against 16–17 in Waywallen, for more CPU, memory and power under music.

**Level with Waywallen**

- Hexagon New: CPU and frames, about 30 a second in both.
- black_clock: 39 different frames a second in both. Waywallen sends 50, because it repeats some.

**Wallarium is behind**

- black_clock appears after 0.78–0.81 s, in linux-wallpaperengine after 0.70–0.75 s.
- niri itself works slightly harder on the two scenes: 4.4–4.9 % of a core against 3.5–3.9 % with Waywallen. The two were placed on different layers, so this is not fully
  like for like.

**Power is not compared here.** Wallarium was measured a day after the others, and the idle of the computer had moved in between, so watts of the two days say nothing about the players. On one and
the same day, 2026-12-23, Wallarium **0.1.0** drew over idle 0.6–0.9 W on the video and 4.9 W (3.1–12.2) on black_clock, Waywallen 1.8–1.9 W and 10.0 W (4.1–11.4); on black_clock
the ranges overlap. Between 0.1.0 and the new build we found [no difference beyond the spread](#board-power-the-build-or-the-evening). Only DOOM Visualizer was measured in all players on one day.

**Two more differences** we came across in Waywallen 0.7.2: the sparks along the sword in
[this scene](https://steamcommunity.com/sharedfiles/filedetails/?id=946001349) do not appear, nor do they in linux-wallpaperengine; and in niri, with the
`place-within-backdrop` rule, the wallpaper does not get the mouse. In Wallarium both work.

## How to read the tables

Cells with several values read Wallarium / Waywallen / linux-wallpaperengine; the interface table has the first two. A cell
is the range over two runs, or the median and the range over more. "Over idle" is the increase over the nearest idle windows
before and after. "n/s": black screen. An increase inside the spread of idle itself is noise.

- **Less work:** linux-wallpaperengine draws both scenes incorrectly. Abstract Landscape keeps one colour, so about 1 % of its pixels
  change between two screenshots instead of nearly all; the Knight clock is tiny and at the bottom. Hexagon New is black.
- **More work:** linux-wallpaperengine redraws the 30 fps video at 60 fps.
- **Different frames** are counted separately from sent ones: a player may send the same picture again.
- **CPU of linux-wallpaperengine depends on the compositor:** 24–29 % of a core for scenes on one monitor under niri, 3–4 % on two virtual ones under KWin.
- **Virtual outputs are not a real second monitor:** nothing is scanned out and the timing differs.
- **niri load is not fully like for like:** this desktop's niri configuration places Wallarium in the backdrop and the other
  two on the ordinary background layer.

## One monitor: DP-1, niri

Idle, 18 windows: system CPU 2.1–8.9 %, compositor CPU 0.1–0.3 %, board 9.1–10.4 W, RAM 6128–6251 MiB, GPU memory 767–768 MiB.

Wallarium: build c5393f25, evening of 2026-12-24. Waywallen and linux-wallpaperengine: morning of 2026-12-23.

That is the idle of the Waywallen and linux-wallpaperengine runs. Idle of the Wallarium runs, 17 windows: system CPU 2.7–7.2 %, compositor CPU 0.0–0.2 %, board 6.1–8.7 W, RAM 3105–3297 MiB, GPU memory 859–859 MiB.

**The idle moved between the two series beyond its own spread, so the comparison does not hold for: Board power over idle, W; Energy per different frame, J; GPU memory over idle, MiB; System RAM over idle, MiB.**

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.47–0.49 | 2.89–2.90 | 0.60–0.84 |
| Start, warm caches, s | 0.28–0.29 | 2.67 | 0.48–0.49 |
| Board power over idle, W | 8.3–9.1 | 8.8–9.5 | 6.9–7.2 |
| GPU load × clock over idle, %·GHz | 14 | 16–18 | 16 |
| GPU memory over idle, MiB | 220 | 270–284 | 380 |
| Player CPU, % of a core | 3.7–3.8 | 16.5–16.9 | 28.3–28.8 |
| System CPU over idle, % | 6–10 | 6–9 | 22–27 |
| Player memory (PSS), MiB | 142 | 274–275 | 232–233 |
| System RAM over idle, MiB | 82–131 | 142–158 | 120–124 |
| Compositor CPU, % | 4.4–4.9 | 3.5–3.9 | 6.2–6.3 |
| Compositor CPU over idle, % | 4.3–4.8 | 3.3–3.7 | 6.0–6.1 |
| Frames sent per second | 60.1–60.2 | 60.3 | 59.8 |
| Frame interval, p99, ms | 18.9–19.5 | 17.9–18.5 | 18.6–18.7 |
| Different frames per second | 60.0–60.2 | 60.1–60.2 | 59.1–59.3 |
| Energy per different frame, J | 0.26–0.27 | 0.31 | 0.28 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.48–0.50 | 2.81 | 0.54 |
| Start, warm caches, s | 0.30–0.31 | 2.70 | 0.46–0.47 |
| Board power over idle, W | 5.4–6.1 | 5.2–8.0 | 5.1–6.9 |
| GPU load × clock over idle, %·GHz | 9–12 | 12 | 13 |
| GPU memory over idle, MiB | 203 | 222 | 352 |
| Player CPU, % of a core | 2.9 | 17.4–18.2 | 23.8–24.5 |
| System CPU over idle, % | 5–10 | 13–14 | 25 |
| Player memory (PSS), MiB | 145–146 | 293–294 | 227–228 |
| System RAM over idle, MiB | 60–104 | 152–191 | 87–127 |
| Compositor CPU, % | 4.7–4.8 | 3.7–3.9 | 6.3 |
| Compositor CPU over idle, % | 4.6–4.7 | 3.5–3.7 | 6.1 |
| Frames sent per second | 60.2 | 60.3 | 59.8–59.9 |
| Frame interval, p99, ms | 19.2–19.4 | 19.2–19.7 | 18.9–20.3 |
| Different frames per second | 60.0–60.2 | 60.3 | 59.3–59.4 |
| Energy per different frame, J | 0.22 | 0.25–0.29 | 0.25–0.27 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.70–0.71 | 2.66–2.67 | 0.81–0.85 |
| Start, warm caches, s | 0.64–0.65 | 2.61–2.62 | 0.75–0.76 |
| Board power over idle, W | 4.5–5.2 | 1.8–1.9 | 10.8–11.6 |
| GPU load × clock over idle, %·GHz | 5–8 | 5 | 23–24 |
| GPU memory over idle, MiB | 269 | 286 | 1051 |
| Player CPU, % of a core | 1.8–2.3 | 2.8–2.9 | 23.0–23.7 |
| System CPU over idle, % | 2–6 | 2–4 | 23–24 |
| Player memory (PSS), MiB | 235 | 309 | 429–431 |
| System RAM over idle, MiB | 103–124 | 165–167 | 311–333 |
| Compositor CPU, % | 2.3–2.4 | 2.0 | 6.0–6.5 |
| Compositor CPU over idle, % | 2.2 | 1.8–1.9 | 5.8–6.4 |
| Frames sent per second | 30.1 | 30.2 | 59.6–59.7 |
| Frame interval, p99, ms | 34.9–37.2 | 34.9–40.5 | 20.5–20.6 |
| Different frames per second | 29.8–29.9 | 29.7 | 30.6–30.7 |
| Energy per different frame, J | 0.37–0.40 | 0.39 | 0.67–0.70 |

### black_clock

Runs: 8 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.84 (0.83–0.85) | 3.45 (3.43–3.47) | 0.78–0.84 |
| Start, warm caches, s | 0.80 (0.78–0.81) | 3.14 (3.13–3.20) | 0.70–0.75 |
| Board power over idle, W | 13.1 (12.0–14.9) | 10.0 (4.1–11.4) | 16.9–17.1 |
| GPU load × clock over idle, %·GHz | 10 (6–20) | 11 (6–26) | 37–44 |
| GPU memory over idle, MiB | 329 (328–393) | 322 (322–322) | 372–393 |
| Player CPU, % of a core | 18.7 (18.4–19.7) | 21.5 (21.1–22.3) | 49.3–50.3 |
| System CPU over idle, % | 17 (15–30) | 16 (14–17) | 45–47 |
| Player memory (PSS), MiB | 594 (593–595) | 703 (676–721) | 733–736 |
| System RAM over idle, MiB | 332 (320–350) | 420 (391–442) | 601–603 |
| Compositor CPU, % | 3.4 (3.2–3.8) | 3.2 (3.1–3.9) | 8.0–8.2 |
| Compositor CPU over idle, % | 3.3 (3.0–3.6) | 3.1 (2.9–3.6) | 7.8–8.0 |
| Frames sent per second | 39.3 (39.0–39.7) | 50.1 (49.6–50.9) | 59.5–59.6 |
| Frame interval, p99, ms | 326.3 (312.0–333.5) | 34.0 (33.8–50.0) | 30.5–31.0 |
| Different frames per second | 39.0 (38.4–39.4) | 39.3 (36.9–40.1) | 33.9–34.5 |
| Energy per different frame, J | 0.54 (0.49–0.57) | 0.50 (0.35–0.55) | 0.77–0.79 |

Runs without a jump of the card to its top state: wallarium 0/8, – W board power; waywallen 2/8, 13.6–15.7 W board power; lwpe 0/2, – W board power.

### Hexagon New

Runs: 2 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.35–2.43 | 4.96 (4.85–5.16) | n/s |
| Start, warm caches, s | 2.05–2.10 | 4.59 (4.25–5.43) | n/s |
| Board power over idle, W | 46.0–53.7 | 46.7 (43.8–50.3) | n/s |
| GPU load × clock over idle, %·GHz | 101–106 | 103 (101–105) | n/s |
| GPU memory over idle, MiB | 398 | 407 (391–407) | n/s |
| Player CPU, % of a core | 121.6–124.4 | 123.9 (123.1–125.6) | n/s |
| System CPU over idle, % | 122–139 | 123 (120–134) | n/s |
| Player memory (PSS), MiB | 592–593 | 691 (687–700) | n/s |
| System RAM over idle, MiB | 312–330 | 408 (377–434) | n/s |
| Compositor CPU, % | 6.9–7.0 | 6.6 (5.5–7.4) | n/s |
| Compositor CPU over idle, % | 6.8 | 6.3 (5.2–7.1) | n/s |
| Frames sent per second | 28.9–30.1 | 30.7 (25.4–31.8) | n/s |
| Frame interval, p99, ms | 46.6–50.4 | 50.4 (50.3–66.7) | n/s |
| Different frames per second | 28.6–29.8 | 29.8 (24.8–31.1) | n/s |
| Energy per different frame, J | 1.87–2.08 | 1.91 (1.77–2.27) | n/s |

## Two virtual outputs, the same wallpaper: KWin

Idle, 20 windows: system CPU 2.0–5.8 %, compositor CPU 0.0–0.1 %, board 9.2–10.5 W, RAM 6259–6767 MiB, GPU memory 850–882 MiB.

Wallarium: build c5393f25, evening of 2026-12-24. Waywallen and linux-wallpaperengine: morning of 2026-12-23.

That is the idle of the Waywallen and linux-wallpaperengine runs. Idle of the Wallarium runs, 15 windows: system CPU 2.8–4.7 %, compositor CPU 0.0–0.1 %, board 6.4–8.2 W, RAM 3330–3493 MiB, GPU memory 941–947 MiB.

**The idle moved between the two series beyond its own spread, so the comparison does not hold for: Board power over idle, W; Energy per different frame, J; GPU memory over idle, MiB; System RAM over idle, MiB.**

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.55–0.61 | 3.07–3.09 | 0.76–1.02 |
| Start, warm caches, s | 0.33 | 2.80–2.83 | 0.63–0.64 |
| Board power over idle, W | 5.9–6.1 | 9.3–9.6 | 17.2–17.4 |
| GPU load × clock over idle, %·GHz | 10 | 14–15 | 15 |
| GPU memory over idle, MiB | 267–270 | 315–318 | 731–734 |
| Player CPU, % of a core | 4.1 | 16.7–17.8 | 3.8–3.9 |
| System CPU over idle, % | 6 | 15–22 | 6 |
| Player memory (PSS), MiB | 121 | 248 | 208 |
| System RAM over idle, MiB | 142–191 | 256–306 | 207–340 |
| Compositor CPU, % | 4.0–4.1 | 2.9–3.3 | 6.1–6.2 |
| Compositor CPU over idle, % | 4.0–4.1 | 2.9–3.3 | 6.1–6.2 |
| Frames sent per second | 59.9–60.0 | 59.8 | 59.6 |
| Frame interval, p99, ms | 16.7 | 18.6–19.0 | 18.3–18.4 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.55–0.57 | 2.96–2.99 | 0.69–0.72 |
| Start, warm caches, s | 0.35–0.37 | 2.87–2.90 | 0.63–0.66 |
| Board power over idle, W | 3.6–4.4 | 6.2–7.2 | 11.8–14.0 |
| GPU load × clock over idle, %·GHz | 5–6 | 10 | 47–51 |
| GPU memory over idle, MiB | 253 | 253–256 | 639–642 |
| Player CPU, % of a core | 3.5–3.9 | 18.4–19.4 | 2.6 |
| System CPU over idle, % | 5–8 | 15–21 | 11–19 |
| Player memory (PSS), MiB | 124 | 266 | 199–200 |
| System RAM over idle, MiB | 126–144 | 256–308 | 260–328 |
| Compositor CPU, % | 2.8–3.6 | 3.3–3.7 | 12.8–14.9 |
| Compositor CPU over idle, % | 2.8–3.6 | 3.3–3.7 | 12.8–14.9 |
| Frames sent per second | 60.0 | 59.8 | 59.6 |
| Frame interval, p99, ms | 16.7–17.5 | 18.7–19.3 | 18.7–20.1 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.83–0.85 | 2.84–3.27 | 1.09–1.49 |
| Start, warm caches, s | 0.70–0.74 | 2.79–2.80 | 1.04–1.40 |
| Board power over idle, W | 3.8–3.9 | 2.7–3.7 | 13.9–14.4 |
| GPU load × clock over idle, %·GHz | 3 | 4–5 | 8 |
| GPU memory over idle, MiB | 325 | 301–304 | 2060–2063 |
| Player CPU, % of a core | 2.7 | 2.5–3.1 | 7.8–8.0 |
| System CPU over idle, % | 4 | 4–6 | 10 |
| Player memory (PSS), MiB | 205–206 | 258–259 | 631 |
| System RAM over idle, MiB | 205–224 | 156–309 | 347–567 |
| Compositor CPU, % | 2.8–3.1 | 1.3–2.0 | 6.4–6.7 |
| Compositor CPU over idle, % | 2.8–3.1 | 1.3–2.0 | 6.4–6.7 |
| Frames sent per second | 30.0 | 30.0–30.1 | 59.4 |
| Frame interval, p99, ms | 33.6 | 33.5–33.6 | 21.0–21.1 |

### black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.96–1.00 | 3.80–3.97 | 1.03–1.69 |
| Start, warm caches, s | 0.91–0.96 | 3.44–3.50 | 1.02–1.29 |
| Board power over idle, W | 4.6–9.6 | 5.3–6.9 | 26.3–26.6 |
| GPU load × clock over idle, %·GHz | 5–6 | 7–11 | 66–68 |
| GPU memory over idle, MiB | 384–385 | 340–349 | 713 |
| Player CPU, % of a core | 19.1–20.6 | 20.4–22.4 | 90.9–91.1 |
| System CPU over idle, % | 17–20 | 15–18 | 82 |
| Player memory (PSS), MiB | 572–573 | 625–636 | 831–870 |
| System RAM over idle, MiB | 358–396 | 270–459 | 420–728 |
| Compositor CPU, % | 3.3–3.4 | 3.3–4.2 | 2.8–3.1 |
| Compositor CPU over idle, % | 3.2–3.3 | 3.3–4.2 | 2.8–3.1 |
| Frames sent per second | 39.1–39.2 | 49.0–49.3 | 32.6–32.7 |
| Frame interval, p99, ms | 314.4–325.4 | 34.9–50.5 | 70.1–77.4 |

### Hexagon New

Runs: 2 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.06–2.09 | 5.19 (5.04–5.41) | n/s |
| Start, warm caches, s | 2.14–2.22 | 4.88 (4.62–5.03) | n/s |
| Board power over idle, W | 49.3–50.6 | 49.5 (46.3–56.9) | n/s |
| GPU load × clock over idle, %·GHz | 103–104 | 106 (104–109) | n/s |
| GPU memory over idle, MiB | 454 | 435 (425–441) | n/s |
| Player CPU, % of a core | 120.6–123.5 | 123.0 (120.7–125.3) | n/s |
| System CPU over idle, % | 121–123 | 124 (118–130) | n/s |
| Player memory (PSS), MiB | 570 | 666 (661–693) | n/s |
| System RAM over idle, MiB | 403–461 | 524 (299–736) | n/s |
| Compositor CPU, % | 4.3–4.4 | 4.3 (4.1–6.6) | n/s |
| Compositor CPU over idle, % | 4.3–4.4 | 4.3 (4.0–6.5) | n/s |
| Frames sent per second | 24.9–30.2 | 30.3 (27.9–31.2) | n/s |
| Frame interval, p99, ms | 48.4–58.4 | 50.3 (50.1–66.4) | n/s |

## Two virtual outputs, different wallpapers: KWin

Idle, 21 windows: system CPU 2.8–8.7 %, compositor CPU 0.0–0.0 %, board 9.3–10.3 W, RAM 6457–6767 MiB, GPU memory 850–882 MiB.

Wallarium: build c5393f25, evening of 2026-12-24. Waywallen and linux-wallpaperengine: morning of 2026-12-23.

That is the idle of the Waywallen and linux-wallpaperengine runs. Idle of the Wallarium runs, 15 windows: system CPU 3.1–8.9 %, compositor CPU 0.0–0.0 %, board 6.9–8.3 W, RAM 3331–3487 MiB, GPU memory 941–957 MiB.

**The idle moved between the two series beyond its own spread, so the comparison does not hold for: Board power over idle, W; Energy per different frame, J; GPU memory over idle, MiB; System RAM over idle, MiB.**

### Abstract Landscape + !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.74–0.77 | 3.30 | 0.99–1.13 |
| Start, warm caches, s | 0.47–0.48 | 3.07–3.11 | 0.78–0.90 |
| Board power over idle, W | 8.3–9.6 | 15.3–15.4 | 17.0–17.2 |
| GPU load × clock over idle, %·GHz | 13–14 | 12 | 33–34 |
| GPU memory over idle, MiB | 408–411 | 471–474 | 712–716 |
| Player CPU, % of a core | 6.3–6.4 | 15.2–17.1 | 3.3–3.4 |
| System CPU over idle, % | 3–4 | 10–47 | 4–7 |
| Player memory (PSS), MiB | 189–190 | 356–358 | 229 |
| System RAM over idle, MiB | 187–219 | 353–432 | 145–159 |
| Compositor CPU, % | 3.4–3.8 | 3.2–3.8 | 6.3–8.6 |
| Compositor CPU over idle, % | 3.4–3.8 | 3.2–3.8 | 6.3–8.6 |
| Frames sent per second | 59.8–60.0 | 59.8 | 59.7 |
| Frame interval, p99, ms | 16.8–19.4 | 18.0 | 18.5–18.7 |

### !!YessirSupra Knight + Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.02 | 3.14 | 1.30–1.35 |
| Start, warm caches, s | 0.82–0.84 | 3.03–3.10 | 1.11–1.20 |
| Board power over idle, W | 6.7–7.4 | 8.1–9.0 | 12.4–15.2 |
| GPU load × clock over idle, %·GHz | 9–11 | 9 | 9 |
| GPU memory over idle, MiB | 458 | 456–459 | 1363–1366 |
| Player CPU, % of a core | 4.7–4.8 | 17.8–19.9 | 5.3–5.6 |
| System CPU over idle, % | 3–5 | 13–14 | 8–36 |
| Player memory (PSS), MiB | 275 | 402–405 | 438–440 |
| System RAM over idle, MiB | 283–310 | 361–449 | 376–413 |
| Compositor CPU, % | 2.4 | 2.3–2.7 | 6.8–7.1 |
| Compositor CPU over idle, % | 2.4 | 2.3–2.7 | 6.8–7.1 |
| Frames sent per second | 30.0 | 30.0 | 59.5 |
| Frame interval, p99, ms | 33.5 | 33.4–33.5 | 20.0–20.1 |

### Animated Forest Snow 4k + black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.12–1.13 | 3.98–4.02 | 1.53–2.21 |
| Start, warm caches, s | 1.11–1.17 | 3.54–3.70 | 1.36–1.47 |
| Board power over idle, W | 8.8–9.1 | 7.3–8.9 | 13.0–13.7 |
| GPU load × clock over idle, %·GHz | 16–18 | 8–9 | 15–16 |
| GPU memory over idle, MiB | 576–581 | 568–575 | 1428–1429 |
| Player CPU, % of a core | 21.1–21.3 | 25.1–26.2 | 49.9 |
| System CPU over idle, % | 17–18 | 17–21 | 46–48 |
| Player memory (PSS), MiB | 715–736 | 738–776 | 914–947 |
| System RAM over idle, MiB | 498–539 | 381–472 | 578–633 |
| Compositor CPU, % | 2.1 | 2.8–3.1 | 5.5–6.0 |
| Compositor CPU over idle, % | 2.1 | 2.8–3.1 | 5.5–6.0 |
| Frames sent per second | 30.0 | 30.0–30.1 | 59.3 |
| Frame interval, p99, ms | 318.3–328.4 | 33.9–34.0 | 29.2–29.3 |

### black_clock + Hexagon New

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.29–2.68 | 6.07–6.14 | – |
| Start, warm caches, s | 2.27–2.31 | 5.63–5.82 | – |
| Board power over idle, W | 64.5–66.8 | 63.0–64.7 | 17.4–22.1 |
| GPU load × clock over idle, %·GHz | 111 | 111–115 | 46–50 |
| GPU memory over idle, MiB | 704–771 | 686–693 | 642–644 |
| Player CPU, % of a core | 144.3–146.7 | 147.3–148.9 | 49.6–50.8 |
| System CPU over idle, % | 146–148 | 143–147 | 48–50 |
| Player memory (PSS), MiB | 881 | 985–1035 | 375–497 |
| System RAM over idle, MiB | 755–789 | 510–793 | 443–468 |
| Compositor CPU, % | 5.3 | 5.9–6.3 | 8.6–8.9 |
| Compositor CPU over idle, % | 5.3 | 5.9–6.3 | 8.6–8.9 |
| Frames sent per second | 22.7–29.3 | 27.3–30.3 | 58.7–58.8 |
| Frame interval, p99, ms | 314.8–326.7 | 50.1–50.3 | 32.5–32.9 |

linux-wallpaperengine shows nothing on the Hexagon New monitor, so its column is not comparable.

### Hexagon New + Abstract Landscape

Runs: 2 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.37–2.39 | 5.36 (5.03–5.82) | – |
| Start, warm caches, s | 2.17–2.19 | 5.03 (4.91–5.22) | – |
| Board power over idle, W | 68.6–71.2 | 67.7 (66.0–69.6) | 8.2–10.4 |
| GPU load × clock over idle, %·GHz | 115–116 | 117 (116–119) | 17 |
| GPU memory over idle, MiB | 595–611 | 657 (643–659) | 735–736 |
| Player CPU, % of a core | 124.8–125.3 | 132.2 (131.4–132.8) | 6.5–6.7 |
| System CPU over idle, % | 125–130 | 133 (129–142) | 8–9 |
| Player memory (PSS), MiB | 635–637 | 780 (767–784) | 311–468 |
| System RAM over idle, MiB | 497–501 | 561 (305–710) | 148–187 |
| Compositor CPU, % | 5.4–5.5 | 6.1 (4.9–6.5) | 6.0–6.1 |
| Compositor CPU over idle, % | 5.4–5.5 | 6.1 (4.9–6.5) | 6.0–6.1 |
| Frames sent per second | 21.3–30.5 | 30.0 (25.2–31.4) | 59.6–59.7 |
| Frame interval, p99, ms | 44.4–68.5 | 50.2 (50.1–50.4) | 17.1–17.2 |

linux-wallpaperengine shows nothing on the Hexagon New monitor, so its column is not comparable.

## No 60 fps limit: DP-1, 180 Hz

| Wallpaper | Frames sent per second | Board power, W |
|---|---:|---:|
| Abstract Landscape | 181 / 181 / 181 | 29–30 / 31–32 / 29–30 |
| !!YessirSupra Knight | 180–181 / 181 / 181–182 | 25–27 / 26 / 26 |
| black_clock | 112–113 / 162 / 63–64 | 23–24 / 24–25 / 47–49 |
| Hexagon New | 30–31 / 29–31 / n/s | 52–60 / 71–72 / n/s |

Wallarium: build c5393f25, 2026-12-24. The other two: 2026-12-23, so do not compare the watts.

These are frames sent, not different ones, which were not counted without the limit. With the 60 fps limit Waywallen repeats part of the frames of black_clock: it sends 50 a second,
and 39 of them differ.

## Pace of web pages in Wallarium: DP-1, 180 Hz

Two passes, up and down. The counter page draws every animation frame; black_clock moves only for part of each second.

| Limit, fps | Page frames per second (requestAnimationFrame) | Counter page, sent per second | Counter page, interval p50 / p99, ms | black_clock, sent per second | black_clock, interval p50, ms | black_clock, board power, W | black_clock, CPU, % |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 60 | 60.0 | 59.9 | 16.7 / 19.5–19.9 | 39.1–39.2 | 16.7 | 18.5–19.4 | 19–20 |
| 90 | 90.0 | 89.9–90.3 | 11.1 / 13.6–14.2 | 57.4–57.5 | 11.1 | 25.1–25.4 | 25–26 |
| 120 | 120.0 | 120.3–120.4 | 8.2 / 10.2 | 74.7–74.8 | 8.2 | 24.5 | 31–32 |
| 144 | 144.0 | 144.4 | 6.2 / 8.2–8.3 | 88.6–88.9 | 6.9–7.0 | 22.4–23.1 | 38 |
| 180 | 180.0 | 180.0 | 5.6 / 7.0–7.1 | 111.2–112.4 | 6.1 | 23.7 | 44 |

## Board power: the build or the evening?

In the series of 2026-12-24 Wallarium drew more power than on 2026-12-23: black_clock 21.1 W instead of 17.1 W with version 0.1.0, both for the whole
card. So both builds were run again in turns the same night, on a virtual output with no other wallpaper running and ordinary windows open:

| black_clock, four runs each | 0.1.0 | c5393f25 |
|---|---:|---:|
| Board power, W, average | 11.7 | 12.3 |
| Board power, W, range | 10.7–13.5 | 11.6–13.3 |
| Frames sent per second | 39.0–39.2 | 38.5–39.6 |
| Time in the two highest power states | 0 | 0 |

The difference is smaller than the spread within one build. In the series the card had spent 44–74 % of the time in its two highest power
states with c5393f25, and up to 52 % with 0.1.0. We found no extra work in the new build and put the increase down to the state of
the computer that evening. The jump did not repeat on the virtual output with either build, so this does not fully settle it for the real monitor.

## Stress test: DOOM Visualizer

[DOOM Visualizer](https://steamcommunity.com/sharedfiles/filedetails/?id=1427088854) is a scene with 27 particle systems whose letters and fire
follow the sound. Everything here was measured on 2026-12-24 on DP-1 in turns, two runs each, limit 60 fps, sound analysis on. Every player heard
the same two songs from the same second. Cells are the range over the two runs; the worst second is the one with the fewest frames in a
15-second window; it is counted from a frame, so it can read one above the average. Board power is the whole card; idle was 7.5 W.

![DOOM Visualizer in silence and under two songs, in each player](../images/doom.jpg)

| | Wallarium | Waywallen | linux-wallpaperengine, current files: no particles | linux-wallpaperengine, earlier particle shader |
|---|---:|---:|---:|---:|
| Start, warm caches, s | 1.5 | 3.5 | 2.4–2.5 | 2.0–2.1 |
| **Silence** | | | | |
| Frames per second, average | 60.1 | 16.9–17.1 | 59.3–59.4 | 4.7 |
| Frames in the worst second | 60 | 17 | 60 | 5 |
| Frame interval, p99, ms | 17.1–17.2 | 62.6–63.9 | 17.4–17.6 | 220.1–227.9 |
| Player CPU, % of a core | 19–20 | 61–62 | 46 | 99 |
| Board power, W | 56 | 24–25 | 51 | 13–15 |
| GPU load × clock, %·GHz | 82–83 | 34–35 | 71 | 13–14 |
| Player memory (PSS), MiB | 548–564 | 342–350 | 1606 | 1727–1729 |
| GPU memory of the player, MiB | 776 | 1605 | 2095 | 2821 |
| **Bfg Division, from 1:00** | | | | |
| Frames per second, average | 56.3–57.1 | 16.0–16.1 | 59.2–59.3 | 4.7 |
| Frames in the worst second | 49–55 | 16 | 60 | 5 |
| Frame interval, p99, ms | 22.4–24.1 | 66.1–66.6 | 17.3–17.5 | 218.8–229.8 |
| Player CPU, % of a core | 137–140 | 59–60 | 45–46 | 99 |
| Board power, W | 71–74 | 23 | 52 | 13–14 |
| GPU load × clock, %·GHz | 93–98 | 31–35 | 72 | 14 |
| Player memory (PSS), MiB | 617–624 | 342–353 | 1605 | 1725–1734 |
| GPU memory of the player, MiB | 784 | 1605 | 2095 | 2821 |
| **Rip & Tear, from 1:25** | | | | |
| Frames per second, average | 55.4 | 16.1–16.3 | 59.2–59.3 | 4.7 |
| Frames in the worst second | 52 | 16–17 | 59–60 | 5 |
| Frame interval, p99, ms | 23.8–24.2 | 65.3–66.8 | 17.4 | 224.2–228.8 |
| Player CPU, % of a core | 138–140 | 60 | 45–47 | 99 |
| Board power, W | 70–72 | 22–23 | 52–53 | 13–14 |
| GPU load × clock, %·GHz | 93–94 | 26–33 | 71–72 | 14 |
| Player memory (PSS), MiB | 617–625 | 342–358 | 1605 | 1707–1734 |
| GPU memory of the player, MiB | 784 | 1605 | 2095 | 2821 |

What each player draws, checked against recordings of Wallpaper Engine 2.7.3:

- **Wallarium:** fire and sparks appear with the music and are gone in silence, as in Wallpaper Engine. Under Bfg Division the amount of fire is
  close to the original; under Rip & Tear there is less of it than there should be. The limit of 60 fps is not held under music:
  55–57 frames on average, 49 in the worst second.
- **Waywallen:** fire and sparks are there and the letters follow the music. The fire also burns in silence.
- **linux-wallpaperengine with the current Wallpaper Engine files:** the letters follow the music, but there is no fire, spark or ash. Version
  a0ddce5 does not compile the particle shader that came with the Wallpaper Engine update of 2026-12-24, so its 59 frames are for
  less work.
- **linux-wallpaperengine with the particle shader from before that update:** the particles are there, burn in silence too and do not follow
  the music. Everything else in the files is the same.

The pictures were taken right after each window, so the moment of the song differs a little from player to player. linux-wallpaperengine ran
with `--silent --fps 60 --layer background --scaling fill` and without `--no-audio-processing`, which switches off its response to sound. In
its three disturbed runs other programs used more than 40 % of a core in one window; the frame rates there match the undisturbed runs.

## Interfaces, measured on 2026-12-22

Measured with build c85e06e. The window has been reworked since (catalog and wallpaper details, among others) and was not measured again.

| State | CPU, % of a core | Memory (PSS), MiB | Board power, W | GPU memory, MiB |
|---|---:|---:|---:|---:|
| Service and tray, no window, no wallpaper | 0.0 / 0.0 | 19 / 207 | 5.7–6.3 / 6.0–6.3 | 0 / 43 |
| Window open, still | 1.7 / 69.6–70.7 | 336–337 / 547–561 | 5.4–5.5 / 41.1–41.5 | 151 / 345 |
| Scrolling the library | 80.3–81.1 / 75.0–78.9 | 337–338 / 557–567 | 14.5–14.6 / 40.5–41.0 | 156–160 / 361 |

## Method

- **Computer:** Ryzen 5 2600, 16 GB RAM, GeForce RTX 4070 SUPER (driver 620.85.02), Linux 7.3.8, on 2026-12-24 Linux 7.4.0; monitor 2560×1440 at 180 Hz
  under niri. Virtual outputs: KWin 6.8.4 `--virtual`, 2560×1440 at 180 Hz each.
- **Two series:** Waywallen and linux-wallpaperengine were measured on the five wallpapers in the morning of 2026-12-23 and not again: their versions are
  still the newest. Wallarium was measured alone in the evening of 2026-12-24 as build c5393f25, with the same wallpapers and windows. Its runs
  do not alternate with theirs, so the idle of both series is given. In between, the system was updated (kernel, Mesa and the packages of
  the graphics driver, whose version stayed the same) and other programs were closed; the idle was about 2.4 W lower.
- **Control:** Waywallen ran Abstract Landscape on DP-1 again before and after the second series. CPU rose from 16.7 to 17.5 % of a core, board power
  fell from 18.7 to 17.8 W; memory, frames and start were the same. GPU load × clock rose from 17.5 to 21.5 and the p99 interval from 18.2 to
  20.7 ms, so do not compare the players by these two. The virtual outputs had no such control.
- **Versions:** Wallarium c5393f25, a build on the way from 0.1.0 to the next version, with CEF 158.0.7; Waywallen 0.7.2 with open-wallpaper-engine 0.4.3, official release files;
  linux-wallpaperengine a0ddce5, a Release build as its README advises, packaged for Arch.
- **Settings:** 60 fps limit (the default is 30 in all three), sound and audio analysis off (on in the stress test), transitions off in Waywallen, an empty
  profile for each player. linux-wallpaperengine runs both monitors from one process.
- **Order:** idle, A, B, C, idle, C, B, A, idle; 10-second windows. Web pages on the real monitor: eight alternating pairs of
  Wallarium and Waywallen, two runs of linux-wallpaperengine. Hexagon New draws at random, so after the first two runs it also got eight
  pairs on two monitors, alone and with Abstract Landscape. In the second series Wallarium had eight runs of black_clock on the real
  monitor and two of everything else. A run starts only on a quiet computer; a run disturbed by other
  programs is repeated.
- **Start:** from launching the player with a saved wallpaper to a frame with real content, seen from the compositor; first with empty
  caches, then again. Files were already in the disk cache. On two monitors it is the later one. The window begins 8 s after it.
- **Load:** board power, clocks and GPU load from NVML; CPU from the player's control group; memory as PSS of all its processes. The card
  changes its clock, so GPU percent says little; load × clock does better, but not between the two series.
- **Different frames:** every composited frame of a separate 10-second window is hashed; the share that differs is applied to the
  frames sent in the measured window. Energy per frame is whole-board power divided by the different frames of one second.
- **Pictures:** the video is compared with frames decoded by FFmpeg, black_clock with the same page in Firefox, scenes with their authored
  layout and colour cycle. Hexagon New is random and has no reference. Only DOOM Visualizer was
  compared with the original Wallpaper Engine.
- **Pointer:** on Hexagon New a virtual pointer drew the same square in every player.
- **No limit:** Wallarium and Waywallen allow at most 240 fps; linux-wallpaperengine was given 1000. The 180 Hz monitor is the ceiling on
  DP-1. Video is left out: its own frame rate is the limit.
- **A tie** means the ranges overlap (with four runs or more, their middle halves), the medians differ by under 5 %, or an increase
  over idle differs by less than the spread of idle itself.
