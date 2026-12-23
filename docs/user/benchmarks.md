# Benchmarks, 2026-12-23

Cells with several values read Wallarium / Waywallen / linux-wallpaperengine; the interface table has the first two. A cell
is the range over two runs, or the median and the range over more. "Over idle" is the increase over the nearest idle windows
before and after. "n/s": black screen. An increase inside the spread of idle itself is noise.

- **Less work:** linux-wallpaperengine draws both scenes incorrectly. Abstract Landscape keeps one colour, so about 1 % of its pixels
  change between two screenshots instead of nearly all; the Knight clock is tiny and at the bottom. Hexagon New is black.
- **More work:** linux-wallpaperengine redraws the 30 fps video at 60 fps.
- **Different frames** are counted separately from sent ones: a player may send the same picture again.
- **CPU of linux-wallpaperengine depends on the compositor:** 24–29 % of a core for scenes under niri, about 2 % under KWin.
- **Virtual outputs are not a real second monitor:** nothing is scanned out and the timing differs.
- **niri load is not fully like for like:** this desktop's niri configuration places Wallarium in the backdrop and the other
  two on the ordinary background layer.

## One monitor: DP-1, niri

Idle, 18 windows: system CPU 2.1–8.9 %, compositor CPU 0.1–0.3 %, board 9.1–10.4 W, RAM 6128–6251 MiB, GPU memory 767–768 MiB.

Wallarium: build 1e10f96, evening of 2026-12-23. Waywallen and linux-wallpaperengine: morning of the same day.

The idle above belongs to the Waywallen and linux-wallpaperengine runs. Idle of the Wallarium runs, 19 windows: system CPU 4.3–7.6 %, compositor CPU 0.2–0.4 %, board 8.7–10.7 W, RAM 6098–6334 MiB, GPU memory 1168–1231 MiB.

Compositor CPU of Wallarium in this section is from the morning series (build 605db64): the desktop had changed by the second one, and
that same build then loaded niri as much as the final one did.

**GPU memory: the idle shifted.** In the evening other open programs held about 400 MiB more of it than in the morning. Each increase is
counted from its own idle, but treat the comparison of GPU memory as approximate.

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.49–0.50 | 2.89–2.90 | 0.60–0.84 |
| Start, warm caches, s | 0.29–0.31 | 2.67 | 0.48–0.49 |
| Board power over idle, W | 6.2–7.1 | 8.8–9.5 | 6.9–7.2 |
| GPU load × clock over idle, %·GHz | 12 | 16–18 | 16 |
| GPU memory over idle, MiB | 220 | 270–284 | 380 |
| Player CPU, % of a core | 3.5–3.7 | 16.5–16.9 | 28.3–28.8 |
| System CPU over idle, % | 4–38 | 6–9 | 22–27 |
| Player memory (PSS), MiB | 140 | 274–275 | 232–233 |
| System RAM over idle, MiB | 80–129 | 142–158 | 120–124 |
| Compositor CPU, % | 4.2 | 3.5–3.9 | 6.2–6.3 |
| Compositor CPU over idle, % | 4.0 | 3.3–3.7 | 6.0–6.1 |
| Frames sent per second | 60.3–60.5 | 60.3 | 59.8 |
| Frame interval, p99, ms | 19.3–19.4 | 17.9–18.5 | 18.6–18.7 |
| Different frames per second | 60.2–60.3 | 60.1–60.2 | 59.1–59.3 |
| Energy per different frame, J | 0.27–0.29 | 0.31 | 0.28 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.50–0.52 | 2.81 | 0.54 |
| Start, warm caches, s | 0.29–0.32 | 2.70 | 0.46–0.47 |
| Board power over idle, W | 1.6–2.0 | 5.2–8.0 | 5.1–6.9 |
| GPU load × clock over idle, %·GHz | 8 | 12 | 13 |
| GPU memory over idle, MiB | 203 | 222 | 352 |
| Player CPU, % of a core | 2.9–3.1 | 17.4–18.2 | 23.8–24.5 |
| System CPU over idle, % | 5–7 | 13–14 | 25 |
| Player memory (PSS), MiB | 144 | 293–294 | 227–228 |
| System RAM over idle, MiB | 68–83 | 152–191 | 87–127 |
| Compositor CPU, % | 4.2–4.3 | 3.7–3.9 | 6.3 |
| Compositor CPU over idle, % | 4.0–4.1 | 3.5–3.7 | 6.1 |
| Frames sent per second | 60.6 | 60.3 | 59.8–59.9 |
| Frame interval, p99, ms | 17.4–17.5 | 19.2–19.7 | 18.9–20.3 |
| Different frames per second | 60.4–60.6 | 60.3 | 59.3–59.4 |
| Energy per different frame, J | 0.19–0.20 | 0.25–0.29 | 0.25–0.27 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.74–0.76 | 2.66–2.67 | 0.81–0.85 |
| Start, warm caches, s | 0.65–0.66 | 2.61–2.62 | 0.75–0.76 |
| Board power over idle, W | 1.1–1.4 | 1.8–1.9 | 10.8–11.6 |
| GPU load × clock over idle, %·GHz | 4 | 5 | 23–24 |
| GPU memory over idle, MiB | 269 | 286 | 1051 |
| Player CPU, % of a core | 1.8 | 2.8–2.9 | 23.0–23.7 |
| System CPU over idle, % | 3–4 | 2–4 | 23–24 |
| Player memory (PSS), MiB | 235 | 309 | 429–431 |
| System RAM over idle, MiB | 112–122 | 165–167 | 311–333 |
| Compositor CPU, % | 2.1–2.3 | 2.0 | 6.0–6.5 |
| Compositor CPU over idle, % | 2.0–2.1 | 1.8–1.9 | 5.8–6.4 |
| Frames sent per second | 30.3 | 30.2 | 59.6–59.7 |
| Frame interval, p99, ms | 33.5–34.2 | 34.9–40.5 | 20.5–20.6 |
| Different frames per second | 29.7–30.1 | 29.7 | 30.6–30.7 |
| Energy per different frame, J | 0.38–0.39 | 0.39 | 0.67–0.70 |

### black_clock

Runs: 8 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.88 (0.87–0.94) | 3.45 (3.43–3.47) | 0.78–0.84 |
| Start, warm caches, s | 0.84 (0.81–0.92) | 3.14 (3.13–3.20) | 0.70–0.75 |
| Board power over idle, W | 7.3 (4.6–9.0) | 10.0 (4.1–11.4) | 16.9–17.1 |
| GPU load × clock over idle, %·GHz | 11 (7–15) | 11 (6–26) | 37–44 |
| GPU memory over idle, MiB | 331 (331–333) | 322 (322–322) | 372–393 |
| Player CPU, % of a core | 19.2 (18.6–20.7) | 21.5 (21.1–22.3) | 49.3–50.3 |
| System CPU over idle, % | 18 (16–32) | 16 (14–17) | 45–47 |
| Player memory (PSS), MiB | 628 (626–629) | 703 (676–721) | 733–736 |
| System RAM over idle, MiB | 324 (269–335) | 420 (391–442) | 601–603 |
| Compositor CPU, % | 3.6 (3.3–3.8) | 3.2 (3.1–3.9) | 8.0–8.2 |
| Compositor CPU over idle, % | 3.4 (3.2–3.6) | 3.1 (2.9–3.6) | 7.8–8.0 |
| Frames sent per second | 39.8 (39.5–40.2) | 50.1 (49.6–50.9) | 59.5–59.6 |
| Frame interval, p99, ms | 322.0 (311.2–333.2) | 34.0 (33.8–50.0) | 30.5–31.0 |
| Different frames per second | 39.0 (38.8–39.6) | 39.3 (36.9–40.1) | 33.9–34.5 |
| Energy per different frame, J | 0.44 (0.36–0.48) | 0.50 (0.35–0.55) | 0.77–0.79 |

Runs without a jump of the card to its top state: wallarium 4/8, 15.6 (14.0–16.4) W board power; waywallen 2/8, 13.6–15.7 W board power; lwpe 0/2, – W board power.

### Hexagon New

Runs: 8 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.32 (2.11–2.50) | 4.96 (4.85–5.16) | n/s |
| Start, warm caches, s | 2.29 (2.18–2.49) | 4.59 (4.25–5.43) | n/s |
| Board power over idle, W | 46.0 (41.3–47.1) | 46.7 (43.8–50.3) | n/s |
| GPU load × clock over idle, %·GHz | 102 (101–105) | 103 (101–105) | n/s |
| GPU memory over idle, MiB | 400 (384–400) | 407 (391–407) | n/s |
| Player CPU, % of a core | 122.6 (121.6–123.6) | 123.9 (123.1–125.6) | n/s |
| System CPU over idle, % | 131 (125–136) | 123 (120–134) | n/s |
| Player memory (PSS), MiB | 619 (618–622) | 691 (687–700) | n/s |
| System RAM over idle, MiB | 301 (280–351) | 408 (377–434) | n/s |
| Compositor CPU, % | 6.5 (5.8–7.9) | 6.6 (5.5–7.4) | n/s |
| Compositor CPU over idle, % | 6.3 (5.5–7.6) | 6.3 (5.2–7.1) | n/s |
| Frames sent per second | 30.2 (24.5–31.1) | 30.7 (25.4–31.8) | n/s |
| Frame interval, p99, ms | 46.6 (44.9–58.9) | 50.4 (50.3–66.7) | n/s |
| Different frames per second | 29.5 (23.7–30.2) | 29.8 (24.8–31.1) | n/s |
| Energy per different frame, J | 1.88 (1.78–2.31) | 1.91 (1.77–2.27) | n/s |

## One virtual output: KWin

Idle, 15 windows: system CPU 2.3–10.0 %, compositor CPU 0.0–0.0 %, board 9.5–10.3 W, RAM 6673–7395 MiB, GPU memory 834–858 MiB.

**All numbers here are from the morning series, with Wallarium build 605db64, not the final one.**

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.53–0.58 | 2.99 | 0.66–0.67 |
| Start, warm caches, s | 0.30–0.31 | 2.75–2.76 | 0.52 |
| Board power over idle, W | 2.4–3.0 | 8.1–9.3 | 8.0–8.5 |
| GPU load × clock over idle, %·GHz | 6–7 | 12–13 | 12 |
| GPU memory over idle, MiB | 211–214 | 275–278 | 399–402 |
| Player CPU, % of a core | 2.8–3.2 | 16.8–17.1 | 1.9–2.1 |
| System CPU over idle, % | 3–26 | 12–13 | 1 |
| Player memory (PSS), MiB | 118 | 248–249 | 209 |
| System RAM over idle, MiB | 136–159 | 198–259 | 196–214 |
| Compositor CPU, % | 2.0–2.2 | 1.5–1.7 | 2.7–2.9 |
| Compositor CPU over idle, % | 2.0–2.2 | 1.5–1.7 | 2.7–2.9 |
| Frames sent per second | 59.9–60.0 | 59.8 | 59.6–59.7 |
| Frame interval, p99, ms | 16.7 | 19.3–22.0 | 17.1 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.55 | 2.92–2.93 | 0.65 |
| Start, warm caches, s | 0.31–0.33 | 2.81 | 0.53–0.54 |
| Board power over idle, W | 0.7–1.2 | 4.8–5.3 | 5.9–6.8 |
| GPU load × clock over idle, %·GHz | 3 | 10 | 11–12 |
| GPU memory over idle, MiB | 194–197 | 213–216 | 343–346 |
| Player CPU, % of a core | 2.3 | 23.0–24.0 | 1.3–1.5 |
| System CPU over idle, % | 2–3 | 19–22 | 2–10 |
| Player memory (PSS), MiB | 122 | 264–266 | 200 |
| System RAM over idle, MiB | 99–104 | 193–236 | 221–238 |
| Compositor CPU, % | 1.6 | 1.9–2.4 | 3.6–3.8 |
| Compositor CPU over idle, % | 1.6 | 1.9–2.4 | 3.6–3.8 |
| Frames sent per second | 60.0 | 59.8 | 59.6–59.7 |
| Frame interval, p99, ms | 16.7 | 18.6–19.3 | 17.0 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.77–0.79 | 2.75–2.77 | 0.89–0.92 |
| Start, warm caches, s | 0.66–0.69 | 2.75–2.83 | 0.83–0.90 |
| Board power over idle, W | 0.5–1.2 | 1.6–2.5 | 7.7–9.8 |
| GPU load × clock over idle, %·GHz | 2 | 3–4 | 7–16 |
| GPU memory over idle, MiB | 266–269 | 277–280 | 1042–1045 |
| Player CPU, % of a core | 1.4–1.7 | 2.5–3.0 | 3.6 |
| System CPU over idle, % | -1–5 | 0–5 | 3–6 |
| Player memory (PSS), MiB | 204–205 | 279–280 | 394–395 |
| System RAM over idle, MiB | -186–56 | 140–367 | 113–300 |
| Compositor CPU, % | 0.9–1.4 | 0.8–1.2 | 4.6–5.2 |
| Compositor CPU over idle, % | 0.9–1.4 | 0.8–1.2 | 4.6–5.2 |
| Frames sent per second | 30.0 | 30.0–30.1 | 59.6 |
| Frame interval, p99, ms | 33.5–33.6 | 33.4 | 20.1–20.2 |

### black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.09 | 3.61–3.67 | 0.92–1.27 |
| Start, warm caches, s | 1.07 | 3.33–3.39 | 0.80–0.88 |
| Board power over idle, W | 4.4–4.9 | 4.7–4.8 | 15.9–16.3 |
| GPU load × clock over idle, %·GHz | 8–10 | 9–10 | 32–48 |
| GPU memory over idle, MiB | 323–330 | 317–324 | 378–400 |
| Player CPU, % of a core | 18.6–19.0 | 21.4–21.5 | 43.1–45.1 |
| System CPU over idle, % | 16–17 | 16–17 | 39–69 |
| Player memory (PSS), MiB | 564–611 | 637–649 | 689–694 |
| System RAM over idle, MiB | 305–402 | 451–621 | 638–653 |
| Compositor CPU, % | 1.3–1.7 | 2.1–2.7 | 3.3–4.3 |
| Compositor CPU over idle, % | 1.3–1.7 | 2.1–2.7 | 3.3–4.3 |
| Frames sent per second | 39.3–39.6 | 49.6–49.9 | 59.5–59.6 |
| Frame interval, p99, ms | 316.2–318.4 | 34.5–34.9 | 28.2–28.8 |

### Hexagon New

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.88–1.97 | 4.70–4.94 | n/s |
| Start, warm caches, s | 1.93–2.00 | 4.41–4.63 | n/s |
| Board power over idle, W | 47.6–49.2 | 44.7–46.1 | n/s |
| GPU load × clock over idle, %·GHz | 102–105 | 102–103 | n/s |
| GPU memory over idle, MiB | 392–448 | 378–385 | n/s |
| Player CPU, % of a core | 120.8–123.3 | 123.4–125.4 | n/s |
| System CPU over idle, % | 120–125 | 122–128 | n/s |
| Player memory (PSS), MiB | 559–567 | 653–665 | n/s |
| System RAM over idle, MiB | 228–464 | 455–537 | n/s |
| Compositor CPU, % | 3.6–4.4 | 3.3–4.7 | n/s |
| Compositor CPU over idle, % | 3.6–4.4 | 3.3–4.7 | n/s |
| Frames sent per second | 26.5–30.7 | 28.8–29.1 | n/s |
| Frame interval, p99, ms | 44.5–60.4 | 50.3 | n/s |

## Two virtual outputs, the same wallpaper: KWin

Idle, 20 windows: system CPU 2.0–5.8 %, compositor CPU 0.0–0.1 %, board 9.2–10.5 W, RAM 6259–6767 MiB, GPU memory 850–882 MiB.

**All numbers here are from the morning series, with Wallarium build 605db64, not the final one.**

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.57–0.60 | 3.07–3.09 | 0.76–1.02 |
| Start, warm caches, s | 0.34–0.36 | 2.80–2.83 | 0.63–0.64 |
| Board power over idle, W | 3.8–5.0 | 9.3–9.6 | 17.2–17.4 |
| GPU load × clock over idle, %·GHz | 13 | 14–15 | 15 |
| GPU memory over idle, MiB | 267–270 | 315–318 | 731–734 |
| Player CPU, % of a core | 4.0 | 16.7–17.8 | 3.8–3.9 |
| System CPU over idle, % | 6–8 | 15–22 | 6 |
| Player memory (PSS), MiB | 119–120 | 248 | 208 |
| System RAM over idle, MiB | 164–170 | 256–306 | 207–340 |
| Compositor CPU, % | 3.0–3.5 | 2.9–3.3 | 6.1–6.2 |
| Compositor CPU over idle, % | 3.0–3.5 | 2.9–3.3 | 6.1–6.2 |
| Frames sent per second | 60.0 | 59.8 | 59.6 |
| Frame interval, p99, ms | 16.7 | 18.6–19.0 | 18.3–18.4 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.58–0.62 | 2.96–2.99 | 0.69–0.72 |
| Start, warm caches, s | 0.35–0.37 | 2.87–2.90 | 0.63–0.66 |
| Board power over idle, W | 2.1–2.3 | 6.2–7.2 | 11.8–14.0 |
| GPU load × clock over idle, %·GHz | 6–7 | 10 | 47–51 |
| GPU memory over idle, MiB | 250–253 | 253–256 | 639–642 |
| Player CPU, % of a core | 3.3–4.0 | 18.4–19.4 | 2.6 |
| System CPU over idle, % | 3–7 | 15–21 | 11–19 |
| Player memory (PSS), MiB | 122–123 | 266 | 199–200 |
| System RAM over idle, MiB | 144–152 | 256–308 | 260–328 |
| Compositor CPU, % | 2.8–3.4 | 3.3–3.7 | 12.8–14.9 |
| Compositor CPU over idle, % | 2.8–3.4 | 3.3–3.7 | 12.8–14.9 |
| Frames sent per second | 60.0 | 59.8 | 59.6 |
| Frame interval, p99, ms | 16.7 | 18.7–19.3 | 18.7–20.1 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.83–0.85 | 2.84–3.27 | 1.09–1.49 |
| Start, warm caches, s | 0.74–0.76 | 2.79–2.80 | 1.04–1.40 |
| Board power over idle, W | 2.2 | 2.7–3.7 | 13.9–14.4 |
| GPU load × clock over idle, %·GHz | 3 | 4–5 | 8 |
| GPU memory over idle, MiB | 306–309 | 301–304 | 2060–2063 |
| Player CPU, % of a core | 2.1–2.4 | 2.5–3.1 | 7.8–8.0 |
| System CPU over idle, % | 3–6 | 4–6 | 10 |
| Player memory (PSS), MiB | 205–220 | 258–259 | 631 |
| System RAM over idle, MiB | 220–426 | 156–309 | 347–567 |
| Compositor CPU, % | 1.8–1.9 | 1.3–2.0 | 6.4–6.7 |
| Compositor CPU over idle, % | 1.8–1.9 | 1.3–2.0 | 6.4–6.7 |
| Frames sent per second | 30.0 | 30.0–30.1 | 59.4 |
| Frame interval, p99, ms | 33.5–33.6 | 33.5–33.6 | 21.0–21.1 |

### black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.22–1.30 | 3.80–3.97 | 1.03–1.69 |
| Start, warm caches, s | 1.18–1.24 | 3.44–3.50 | 1.02–1.29 |
| Board power over idle, W | 5.5–6.1 | 5.3–6.9 | 26.3–26.6 |
| GPU load × clock over idle, %·GHz | 6–8 | 7–11 | 66–68 |
| GPU memory over idle, MiB | 371–380 | 340–349 | 713 |
| Player CPU, % of a core | 19.1–19.5 | 20.4–22.4 | 90.9–91.1 |
| System CPU over idle, % | 16–27 | 15–18 | 82 |
| Player memory (PSS), MiB | 559–563 | 625–636 | 831–870 |
| System RAM over idle, MiB | 341–367 | 270–459 | 420–728 |
| Compositor CPU, % | 2.4–2.7 | 3.3–4.2 | 2.8–3.1 |
| Compositor CPU over idle, % | 2.4–2.7 | 3.3–4.2 | 2.8–3.1 |
| Frames sent per second | 39.0–39.2 | 49.0–49.3 | 32.6–32.7 |
| Frame interval, p99, ms | 322.4–330.3 | 34.9–50.5 | 70.1–77.4 |

### Hexagon New

Runs: 8 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.15 (1.99–2.33) | 5.19 (5.04–5.41) | n/s |
| Start, warm caches, s | 2.09 (2.01–2.30) | 4.88 (4.62–5.03) | n/s |
| Board power over idle, W | 48.3 (45.1–51.8) | 49.5 (46.3–56.9) | n/s |
| GPU load × clock over idle, %·GHz | 105 (101–106) | 106 (104–109) | n/s |
| GPU memory over idle, MiB | 464 (444–528) | 435 (425–441) | n/s |
| Player CPU, % of a core | 122.7 (121.4–125.8) | 123.0 (120.7–125.3) | n/s |
| System CPU over idle, % | 122 (122–138) | 124 (118–130) | n/s |
| Player memory (PSS), MiB | 570 (568–591) | 666 (661–693) | n/s |
| System RAM over idle, MiB | 491 (344–633) | 524 (299–736) | n/s |
| Compositor CPU, % | 4.9 (4.2–5.9) | 4.3 (4.1–6.6) | n/s |
| Compositor CPU over idle, % | 4.9 (4.1–5.8) | 4.3 (4.0–6.5) | n/s |
| Frames sent per second | 29.3 (22.1–30.3) | 30.3 (27.9–31.2) | n/s |
| Frame interval, p99, ms | 47.6 (45.1–68.6) | 50.3 (50.1–66.4) | n/s |

## Two virtual outputs, different wallpapers: KWin

Idle, 21 windows: system CPU 2.8–8.7 %, compositor CPU 0.0–0.0 %, board 9.3–10.3 W, RAM 6457–6767 MiB, GPU memory 850–882 MiB.

**All numbers here are from the morning series, with Wallarium build 605db64, not the final one.**

### Abstract Landscape + !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.77 | 3.30 | 0.99–1.13 |
| Start, warm caches, s | 0.46–0.51 | 3.07–3.11 | 0.78–0.90 |
| Board power over idle, W | 7.8–7.9 | 15.3–15.4 | 17.0–17.2 |
| GPU load × clock over idle, %·GHz | 12–15 | 12 | 33–34 |
| GPU memory over idle, MiB | 408–411 | 471–474 | 712–716 |
| Player CPU, % of a core | 6.0–6.2 | 15.2–17.1 | 3.3–3.4 |
| System CPU over idle, % | 5–11 | 10–47 | 4–7 |
| Player memory (PSS), MiB | 188–211 | 356–358 | 229 |
| System RAM over idle, MiB | 231–273 | 353–432 | 145–159 |
| Compositor CPU, % | 3.4–3.5 | 3.2–3.8 | 6.3–8.6 |
| Compositor CPU over idle, % | 3.4–3.5 | 3.2–3.8 | 6.3–8.6 |
| Frames sent per second | 59.8–60.0 | 59.8 | 59.7 |
| Frame interval, p99, ms | 16.7–19.5 | 18.0 | 18.5–18.7 |

### !!YessirSupra Knight + Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.97–0.99 | 3.14 | 1.30–1.35 |
| Start, warm caches, s | 0.86–0.88 | 3.03–3.10 | 1.11–1.20 |
| Board power over idle, W | 5.5–6.2 | 8.1–9.0 | 12.4–15.2 |
| GPU load × clock over idle, %·GHz | 8–11 | 9 | 9 |
| GPU memory over idle, MiB | 447–448 | 456–459 | 1363–1366 |
| Player CPU, % of a core | 4.1–4.3 | 17.8–19.9 | 5.3–5.6 |
| System CPU over idle, % | 3–4 | 13–14 | 8–36 |
| Player memory (PSS), MiB | 313–315 | 402–405 | 438–440 |
| System RAM over idle, MiB | 222–311 | 361–449 | 376–413 |
| Compositor CPU, % | 2.4–3.0 | 2.3–2.7 | 6.8–7.1 |
| Compositor CPU over idle, % | 2.4–3.0 | 2.3–2.7 | 6.8–7.1 |
| Frames sent per second | 30.0 | 30.0 | 59.5 |
| Frame interval, p99, ms | 33.4 | 33.4–33.5 | 20.0–20.1 |

### Animated Forest Snow 4k + black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.36–1.42 | 3.98–4.02 | 1.53–2.21 |
| Start, warm caches, s | 1.34–1.36 | 3.54–3.70 | 1.36–1.47 |
| Board power over idle, W | 8.9–9.9 | 7.3–8.9 | 13.0–13.7 |
| GPU load × clock over idle, %·GHz | 13–15 | 8–9 | 15–16 |
| GPU memory over idle, MiB | 583–642 | 568–575 | 1428–1429 |
| Player CPU, % of a core | 20.4–21.2 | 25.1–26.2 | 49.9 |
| System CPU over idle, % | 16–18 | 17–21 | 46–48 |
| Player memory (PSS), MiB | 724–736 | 738–776 | 914–947 |
| System RAM over idle, MiB | 463–569 | 381–472 | 578–633 |
| Compositor CPU, % | 2.7 | 2.8–3.1 | 5.5–6.0 |
| Compositor CPU over idle, % | 2.7 | 2.8–3.1 | 5.5–6.0 |
| Frames sent per second | 30.0 | 30.0–30.1 | 59.3 |
| Frame interval, p99, ms | 312.9–320.5 | 33.9–34.0 | 29.2–29.3 |

### black_clock + Hexagon New

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.37–2.48 | 6.07–6.14 | – |
| Start, warm caches, s | 2.21–2.71 | 5.63–5.82 | – |
| Board power over idle, W | 62.9–63.4 | 63.0–64.7 | 17.4–22.1 |
| GPU load × clock over idle, %·GHz | 110 | 111–115 | 46–50 |
| GPU memory over idle, MiB | 707–715 | 686–693 | 642–644 |
| Player CPU, % of a core | 142.6–145.7 | 147.3–148.9 | 49.6–50.8 |
| System CPU over idle, % | 143–151 | 143–147 | 48–50 |
| Player memory (PSS), MiB | 884–893 | 985–1035 | 375–497 |
| System RAM over idle, MiB | 572–680 | 510–793 | 443–468 |
| Compositor CPU, % | 5.7–6.5 | 5.9–6.3 | 8.6–8.9 |
| Compositor CPU over idle, % | 5.7–6.5 | 5.9–6.3 | 8.6–8.9 |
| Frames sent per second | 29.0–29.2 | 27.3–30.3 | 58.7–58.8 |
| Frame interval, p99, ms | 316.3–327.0 | 50.1–50.3 | 32.5–32.9 |

linux-wallpaperengine shows nothing on the Hexagon New monitor, so its column is not comparable.

### Hexagon New + Abstract Landscape

Runs: 8 / 8 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.32 (2.09–2.50) | 5.36 (5.03–5.82) | – |
| Start, warm caches, s | 2.36 (2.12–2.54) | 5.03 (4.91–5.22) | – |
| Board power over idle, W | 68.0 (66.0–68.9) | 67.7 (66.0–69.6) | 8.2–10.4 |
| GPU load × clock over idle, %·GHz | 114 (113–116) | 117 (116–119) | 17 |
| GPU memory over idle, MiB | 630 (589–669) | 657 (643–659) | 735–736 |
| Player CPU, % of a core | 125.9 (122.1–127.5) | 132.2 (131.4–132.8) | 6.5–6.7 |
| System CPU over idle, % | 127 (119–135) | 133 (129–142) | 8–9 |
| Player memory (PSS), MiB | 662 (633–672) | 780 (767–784) | 311–468 |
| System RAM over idle, MiB | 428 (339–640) | 561 (305–710) | 148–187 |
| Compositor CPU, % | 6.3 (4.9–7.3) | 6.1 (4.9–6.5) | 6.0–6.1 |
| Compositor CPU over idle, % | 6.3 (4.9–7.3) | 6.1 (4.9–6.5) | 6.0–6.1 |
| Frames sent per second | 26.6 (24.5–30.5) | 30.0 (25.2–31.4) | 59.6–59.7 |
| Frame interval, p99, ms | 55.5 (44.4–60.6) | 50.2 (50.1–50.4) | 17.1–17.2 |

linux-wallpaperengine shows nothing on the Hexagon New monitor, so its column is not comparable.

## No 60 fps limit: DP-1, 180 Hz

| Wallpaper | Frames sent per second | Board power, W |
|---|---:|---:|
| Abstract Landscape | 182 / 181 / 181 | 28 / 31–32 / 29–30 |
| !!YessirSupra Knight | 182 / 181 / 181–182 | 23–24 / 26 / 26 |
| black_clock | 113–114 / 162 / 63–64 | 23–24 / 24–25 / 47–49 |
| Hexagon New | 27–30 / 29–31 / n/s | 55 / 71–72 / n/s |

Wallarium: the final build. The other two: morning series.

## No 60 fps limit: virtual output, 480 Hz

| Wallpaper | Frames sent per second | Board power, W |
|---|---:|---:|
| Abstract Landscape | 240 / 237 / 436–437 | 26 / 32–33 / 43–44 |
| !!YessirSupra Knight | 240 / 237 / 479 | 15–16 / 26–27 / 32–33 |
| black_clock | 39–40 / 194 / 164 | 14 / 24 / 48–49 |
| Hexagon New | 24–27 / 29 / n/s | 56–57 / 73–74 / n/s |

**Morning series, Wallarium build 605db64. That build still held web pages to 60 fps, so its black_clock number here is not what the final
build does; the final one has no such limit.**

## Pace of web pages in Wallarium: DP-1, 180 Hz

Two passes, up and down. The counter page draws every animation frame; black_clock moves only for part of each second.

| Limit, fps | Page frames per second (requestAnimationFrame) | Counter page, sent per second | Counter page, interval p50 / p99, ms | black_clock, sent per second | black_clock, interval p50, ms | black_clock, board power, W | black_clock, CPU, % |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 60 | 60.0 | 60.6 | 16.3–16.4 / 18.8–19.2 | 39.3–39.7 | 16.7 | 14.8–17.6 | 19–20 |
| 90 | 90.0 | 90.7–91.0 | 11.1 / 13.2–13.5 | 57.6–57.8 | 11.1 | 21.1–24.2 | 26 |
| 120 | 120.0 | 121.2–121.3 | 8.2–8.3 / 8.5–10.2 | 74.7–75.0 | 8.2–8.3 | 22.9–28.9 | 32–33 |
| 144 | 144.0 | 145.5 | 6.9 / 7.0–8.2 | 88.4–89.4 | 6.9 | 21.8–24.6 | 38–39 |
| 180 | 180.0 | 181.7 | 5.6 / 6.6 | 111.6 | 5.9–6.0 | 23.1–23.7 | 44–45 |

## Interfaces, measured on 2026-12-22

Measured with build c85e06e. The window has been reworked since (catalog and wallpaper details, among others) and was not measured again.

| State | CPU, % of a core | Memory (PSS), MiB | Board power, W | GPU memory, MiB |
|---|---:|---:|---:|---:|
| Service and tray, no window, no wallpaper | 0.0 / 0.0 | 19 / 207 | 5.7–6.3 / 6.0–6.3 | 0 / 43 |
| Window open, still | 1.7 / 69.6–70.7 | 336–337 / 547–561 | 5.4–5.5 / 41.1–41.5 | 151 / 345 |
| Scrolling the library | 80.3–81.1 / 75.0–78.9 | 337–338 / 557–567 | 14.5–14.6 / 40.5–41.0 | 156–160 / 361 |

## Method

- **Computer:** Ryzen 5 2600, 16 GB RAM, GeForce RTX 4070 SUPER (driver 620.85.02), Linux 7.3.8; monitor 2560×1440 at 180 Hz
  under niri. Virtual outputs: KWin 6.8.4 `--virtual`, 2560×1440 at 180 Hz each.
- **Two series:** all three programs were measured in turns in the morning of 2026-12-23, Wallarium as build 605db64. Its final build (1e10f96) was
  measured alone that evening on the real monitor, with the same wallpapers, windows and number of runs; the other two had not changed.
  Its runs do not alternate with theirs, so the idle of both series is given, and a shift of the idle is pointed out. The virtual outputs were
  not measured again: their tables show 605db64.
- **niri load:** in the evening build 605db64, too, loaded niri more than in the morning (Abstract Landscape: 4.9–5.1 % instead of 4.2 %), and
  no less than the final build, in runs taken in turns. The desktop had changed, not Wallarium, so niri's load at 60 fps is compared within the
  morning series.
- **Versions:** Wallarium 0.1.0 (1e10f96) with CEF 158.0.7; Waywallen 0.7.2 with open-wallpaper-engine 0.4.3, official release files;
  linux-wallpaperengine a0ddce5, a Release build as its README advises, packaged for Arch.
- **Settings:** 60 fps limit (the default is 30 in all three), sound and audio analysis off, transitions off in Waywallen, an empty
  profile for each player. linux-wallpaperengine runs both monitors from one process.
- **Order:** idle, A, B, C, idle, C, B, A, idle; 10-second windows. Web pages on the real monitor: eight alternating pairs of
  Wallarium and Waywallen, two runs of linux-wallpaperengine. Hexagon New draws at random, so after the first two runs it also got eight
  pairs on two monitors, alone and with Abstract Landscape. A run starts only on a quiet computer; a run disturbed by other
  programs is repeated.
- **Start:** from launching the player with a saved wallpaper to a frame with real content, seen from the compositor; first with empty
  caches, then again. Files were already in the disk cache. On two monitors it is the later one. The window begins 8 s after it.
- **Load:** board power, clocks and GPU load from NVML; CPU from the player's control group; memory as PSS of all its processes. The card
  changes its clock, so compare power or load × clock, not GPU percent.
- **Different frames:** every composited frame of a separate 10-second window is hashed; the share that differs is applied to the
  frames sent in the measured window. Energy per frame is whole-board power divided by that.
- **Pictures:** the video is compared with frames decoded by FFmpeg, black_clock with the same page in Firefox, scenes with their authored
  layout and colour cycle. Hexagon New is random and has no reference. The original Wallpaper Engine was not compared.
- **Pointer:** on Hexagon New a virtual pointer drew the same square in every player.
- **No limit:** Wallarium and Waywallen allow at most 240 fps; linux-wallpaperengine was given 1000. The 180 Hz monitor is the ceiling on
  DP-1. Video is left out: its own frame rate is the limit.
- **A tie** means the ranges overlap (with four runs or more, their middle halves), the medians differ by under 5 %, or an increase
  over idle differs by less than the spread of idle itself.
