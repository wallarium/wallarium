# Benchmarks, 2026-12-23 to 2026-12-25

Wallarium 0.2.0, [Waywallen](https://github.com/waywallen/waywallen) 0.7.2 and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) a0ddce5: five wallpapers on a desktop computer and on a laptop, two virtual monitors, and a heavy scene, DOOM Visualizer.

- [In short](#in-short)
- [How to read the tables](#how-to-read-the-tables)
- [One monitor](#one-monitor-dp-1-niri), [a laptop with Intel graphics](#laptop-with-intel-graphics-edp-1-niri), two virtual monitors with [the same wallpaper](#two-virtual-outputs-the-same-wallpaper-kwin) and with
  [different ones](#two-virtual-outputs-different-wallpapers-kwin)
- [No 60 fps limit](#no-60-fps-limit-dp-1-180-hz), [pace of web pages](#pace-of-web-pages-in-wallarium-dp-1-180-hz)
- [Stress test: DOOM Visualizer](#stress-test-doom-visualizer)
- [Interfaces](#interfaces-measured-on-2026-12-22)
- [Method](#method)

## In short

One monitor of the desktop computer, 60 fps limit. The wallpapers: two scenes (Abstract Landscape, Knight), one 4K video, two web pages (black_clock, Hexagon New).

![The same five wallpapers in three players](../images/comparison.jpg)

<sub>Wallarium on 24 December, the others on the 23rd, on virtual monitors. The moments differ, so the clocks show different times, and Hexagon New draws at random.</sub>

**Wallarium is ahead**

- of Waywallen in start time and memory on all five; in CPU on the two scenes: 3–4 % of a core against 18–19 %; in board power on the scenes and the video: 4.8–8.4 W over idle against
  7.9–10.5 W;
- of linux-wallpaperengine in memory, CPU and board power on all four that it shows, and in start time on the scenes and the video;
- in the heavy scene: 55–60 frames a second against 16–17 in Waywallen, for more CPU, memory and power under music.

**Level with Waywallen**

- black_clock: board power, 13 W over idle in both, and 39–40 different frames a second. Waywallen sends 50, because it repeats some.
- Hexagon New: CPU and energy per frame.

**Wallarium is behind**

- Hexagon New: 28.0 frames a second (18.3–30.2) against 29.0 (28.2–29.9) in Waywallen. Two of our eight runs were slow, 18.3 and 24.0; we do not know why yet.
- black_clock appears after 0.78–0.82 s, in linux-wallpaperengine after 0.72–0.78 s.
- niri itself works slightly harder on the scenes and the video: 2.9–5.4 % of a core against 2.7–5.2 % with Waywallen. The two were placed on different layers, so this is not fully
  like for like.

**On the laptop** power on the scenes and the video is level with Waywallen: the difference is smaller than the spread of idle. Against linux-wallpaperengine Wallarium takes less power, memory and
graphics time on everything it shows, but more CPU on the scenes: 10 % of a core against 5–6 %. Hexagon New runs there at 16–17 frames a second.

**Two more differences** we came across in Waywallen 0.7.2: the sparks along the sword in
[this scene](https://steamcommunity.com/sharedfiles/filedetails/?id=946001349) do not appear, nor do they in linux-wallpaperengine; and in niri, with the
`place-within-backdrop` rule, the wallpaper does not get the mouse. In Wallarium both work.

## How to read the tables

Cells with several values read Wallarium / Waywallen / linux-wallpaperengine; the interface table has the first two. A cell
is the range over two runs, or the median and the range over more. "Over idle" is the increase over the nearest idle windows
before and after. "n/s": black screen. An increase inside the spread of idle itself is noise.

- **Less work:** linux-wallpaperengine draws both scenes incorrectly. Abstract Landscape keeps one colour, so about 1 % of its pixels
  change between two screenshots instead of nearly all; the Knight clock is tiny and at the bottom. Hexagon New is black. Since the Wallpaper Engine update of
  2026-12-24 it does not draw the dust of Abstract Landscape either.
- **More work:** linux-wallpaperengine redraws the 30 fps video at 60 fps.
- **Different frames** are counted separately from sent ones: a player may send the same picture again.
- **CPU of linux-wallpaperengine depends on the compositor:** 20–24 % of a core for scenes on one monitor under niri, 3–4 % on two virtual ones under KWin.
- **Virtual outputs are not a real second monitor:** nothing is scanned out and the timing differs.
- **niri load is not fully like for like:** this desktop's niri configuration places Wallarium in the backdrop and the other
  two on the ordinary background layer.

## One monitor: DP-1, niri

Idle, 19 windows: system CPU 9.4–11.8 %, compositor CPU 0.2–0.4 %, board 7.0–8.8 W, RAM 6212–6856 MiB, GPU memory 1349–1426 MiB.

Wallarium 0.2.0, Waywallen and linux-wallpaperengine in turn, 2026-12-25. linux-wallpaperengine was not run on Hexagon New again: it shows a black screen there.

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.50–0.51 | 2.91 | 0.61–0.73 |
| Start, warm caches, s | 0.29–0.31 | 2.68–2.69 | 0.50 |
| Board power over idle, W | 8.3–8.4 | 10.3–10.7 | 15.0–15.8 |
| Board power, W | 16.3–16.6 | 18.5–18.6 | 22.9–24.1 |
| Time in the two highest power states, % | 0 | 0 | 44–62 |
| GPU load × clock over idle, %·GHz | 13–14 | 20–21 | 19 |
| GPU memory of the player, MiB | 201 | 239 | 343 |
| Player CPU, % of a core | 3.9–4.1 | 18.0–18.7 | 20.2–22.2 |
| System CPU over idle, % | 5–7 | 15–16 | 23–24 |
| Player memory (PSS), MiB | 140 | 271 | 228–229 |
| Compositor CPU, % | 5.2–5.4 | 4.8–5.1 | 7.4–7.7 |
| Different frames per second | 59.8–60.1 | 60.1–60.2 | 59.3–59.4 |
| Frames sent per second | 60.0–60.1 | 60.1–60.2 | 59.3–59.4 |
| Frames sent in the worst second | 59 | 59–60 | 58–59 |
| Frame interval, p99, ms | 19.6–19.8 | 20.0–20.3 | 19.7–20.9 |
| Energy per different frame, J | 0.27–0.28 | 0.31 | 0.39–0.41 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.49–0.51 | 2.82 | 0.54–0.56 |
| Start, warm caches, s | 0.30–0.31 | 2.70–2.72 | 0.48 |
| Board power over idle, W | 4.4–6.1 | 8.2–8.9 | 8.2–8.3 |
| Board power, W | 12.8–14.5 | 16.6–17.3 | 16.6–16.7 |
| Time in the two highest power states, % | 0 | 0 | 0 |
| GPU load × clock over idle, %·GHz | 15 | 15 | 15–18 |
| GPU memory of the player, MiB | 184 | 177 | 317 |
| Player CPU, % of a core | 3.2–3.3 | 17.9–18.6 | 23.9 |
| System CPU over idle, % | 6–7 | 16–19 | 26–34 |
| Player memory (PSS), MiB | 144 | 286–288 | 221 |
| Compositor CPU, % | 5.2–5.4 | 4.2–5.2 | 7.8–8.2 |
| Different frames per second | 59.7–59.9 | 60.0 | 59.4 |
| Frames sent per second | 59.8–59.9 | 60.1–60.2 | 59.4 |
| Frames sent in the worst second | 59 | 59–60 | 59 |
| Frame interval, p99, ms | 19.8–21.8 | 20.9–23.4 | 21.0–24.1 |
| Energy per different frame, J | 0.21–0.24 | 0.28–0.29 | 0.28 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.73 | 2.66 | 0.83–0.86 |
| Start, warm caches, s | 0.64–0.65 | 2.62–2.64 | 0.75–0.78 |
| Board power over idle, W | 4.3–5.3 | 7.5–8.2 | 11.5–12.5 |
| Board power, W | 11.7–13.0 | 14.9–15.9 | 19.1–19.9 |
| Time in the two highest power states, % | 0 | 0 | 0 |
| GPU load × clock over idle, %·GHz | 11–12 | 14–19 | 11–13 |
| GPU memory of the player, MiB | 238 | 245 | 1010 |
| Player CPU, % of a core | 2.2–2.4 | 2.8–5.0 | 29.3–30.3 |
| System CPU over idle, % | 3–4 | 4–7 | 30–31 |
| Player memory (PSS), MiB | 229 | 272–304 | 422 |
| Compositor CPU, % | 2.9–3.1 | 2.7–2.8 | 7.8–8.1 |
| Different frames per second | 30.0–30.2 | 30.1–30.2 | 30.7–30.9 |
| Frames sent per second | 30.2 | 30.1–30.2 | 59.2–59.3 |
| Frames sent in the worst second | 30 | 30 | 59 |
| Frame interval, p99, ms | 36.8–40.2 | 35.0–47.1 | 21.8–21.9 |
| Energy per different frame, J | 0.39–0.43 | 0.49–0.53 | 0.62–0.65 |

### black_clock

Runs: 4 / 4 / 4.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.86 (0.84–0.87) | 3.47 (3.44–3.49) | 0.82 (0.78–0.95) |
| Start, warm caches, s | 0.81 (0.78–0.82) | 3.17 (3.14–3.18) | 0.75 (0.72–0.78) |
| Board power over idle, W | 13.4 (11.8–13.9) | 13.2 (12.4–13.7) | 15.8 (14.5–17.3) |
| Board power, W | 21.8 (19.8–22.3) | 21.5 (20.9–21.7) | 24.1 (23.0–25.2) |
| Time in the two highest power states, % | 63 (50–74) | 63 (54–68) | 45 (32–48) |
| GPU load × clock over idle, %·GHz | 9 (8–15) | 14 (9–21) | 56 (54–63) |
| GPU memory of the player, MiB | 245 (243–311) | 228 (228–230) | 344 (332–355) |
| Player CPU, % of a core | 19.4 (19.0–20.6) | 22.7 (22.5–23.4) | 53.2 (52.4–55.1) |
| System CPU over idle, % | 18 (16–20) | 19 (18–22) | 53 (51–56) |
| Player memory (PSS), MiB | 587 (586–587) | 685 (649–705) | 726 (721–731) |
| Compositor CPU, % | 4.0 (3.8–4.3) | 4.2 (3.9–4.6) | 10.1 (9.7–10.3) |
| Different frames per second | 39.4 (39.2–39.6) | 39.7 (39.5–40.8) | 34.3 (33.0–35.3) |
| Frames sent per second | 39.4 (39.2–39.6) | 50.3 (50.0–50.6) | 59.0 (59.0–59.1) |
| Frames sent in the worst second | 37 (36–38) | 46 (46–47) | 58 |
| Frame interval, p99, ms | 323.1 (315.3–331.2) | 34.0 (33.6–36.4) | 32.0 (31.5–32.7) |
| Energy per different frame, J | 0.56 (0.50–0.56) | 0.53 (0.53–0.55) | 0.71 (0.68–0.73) |

### Hexagon New

Runs: 8 / 8 / 0.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 2.24 (2.09–2.50) | 5.02 (4.79–5.46) | n/s |
| Start, warm caches, s | 2.33 (1.96–2.50) | 4.62 (4.40–4.96) | n/s |
| Board power over idle, W | 47.0 (42.2–51.0) | 50.1 (46.3–55.8) | n/s |
| Board power, W | 55.4 (50.5–58.7) | 57.9 (54.9–64.3) | n/s |
| Time in the two highest power states, % | 100 | 100 | n/s |
| GPU load × clock over idle, %·GHz | 101 (99–103) | 103 (102–106) | n/s |
| GPU memory of the player, MiB | 308 (300–380) | 297 (281–297) | n/s |
| Player CPU, % of a core | 123.3 (119.2–126.1) | 121.5 (120.3–122.6) | n/s |
| System CPU over idle, % | 132 (124–143) | 134 (123–154) | n/s |
| Player memory (PSS), MiB | 585 (583–589) | 678 (676–688) | n/s |
| Compositor CPU, % | 7.8 (6.9–8.6) | 6.8 (6.6–8.1) | n/s |
| Different frames per second | 28.0 (18.3–30.2) | 29.0 (28.2–29.9) | n/s |
| Frames sent per second | 28.1 (18.3–30.2) | 29.1 (28.3–30.1) | n/s |
| Frames sent in the worst second | 23 (17–29) | 27 (26–28) | n/s |
| Frame interval, p99, ms | 52.6 (48.5–78.8) | 50.6 (50.5–64.8) | n/s |
| Energy per different frame, J | 2.00 (1.74–3.00) | 1.96 (1.90–2.23) | n/s |

## Laptop with Intel graphics: eDP-1, niri

Idle, 12 windows: system CPU 18.2–35.6 %, processor package 5.7–6.8 W, RAM 4471–4659 MiB.

Core Ultra 9 285H with Arc 140T graphics, its own 2880×1800 screen at 120 Hz and scale 1.25, on mains power, 2026-12-25; the three programs in turn. **The power is not that of the graphics card of the table
above and not that of the whole laptop:** it is the processor package, the CPU cores together with the built-in graphics, without the screen and the memory.

- **The two web pages in Waywallen are not measured ("–").** They did not appear on this laptop in any of the four runs; on the desktop computer the same ones work. The laptop's session was faulty at the time: its
  service manager did not answer on the session bus. We did not look for the cause.
- **linux-wallpaperengine** draws black_clock smaller than the others here; the rest of its picture is as on the desktop computer.
- **Memory:** built-in graphics use the ordinary RAM. What the driver holds for a player is the row "Graphics memory"; PSS may not include it.

### Abstract Landscape

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.27–0.28 | 2.31–2.36 | 0.33–0.75 |
| Start, warm caches, s | 0.14–0.15 | 2.25–2.27 | 0.33 |
| Processor package power over idle, W | 2.1–3.3 | 3.3–3.9 | 5.3–7.1 |
| of it the CPU cores, W | -0.0–1.3 | 0.7–1.4 | -0.4–1.3 |
| of it the uncore counter, W | 1.2 | 1.5 | 3.7–3.9 |
| Processor package power, W | 8.8–9.5 | 10.0–10.1 | 12.0–13.3 |
| Graphics time of the player, % | 26–27 | 30–32 | 54–57 |
| Graphics time of the compositor, % | 7 | 5 | 10 |
| Graphics memory of the player, MiB | 236 | 476 | 487 |
| Player CPU, % of a core | 10.1 | 21.7–25.7 | 5.1–6.0 |
| Player memory (PSS), MiB | 64–66 | 88–94 | 161 |
| Compositor CPU, % | 9.3–9.5 | 6.7–6.9 | 12.9–14.0 |
| Different frames per second | 59.8 | 59.3–59.5 | 55.8–56.3 |
| Frames sent per second | 59.8 | 59.3–59.5 | 55.8–56.3 |
| Frames sent in the worst second | 58–59 | 56–58 | 51–53 |
| Frame interval, p99, ms | 19.5–20.9 | 21.9–23.8 | 35.1–35.7 |

### !!YessirSupra Knight

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.25 | 2.25–2.28 | 0.35–0.39 |
| Start, warm caches, s | 0.11 | 2.24 | 0.28–0.32 |
| Processor package power over idle, W | 2.4–2.6 | 2.6–2.9 | 4.0–5.3 |
| of it the CPU cores, W | 0.9–1.2 | 1.0–1.2 | 0.0–1.3 |
| of it the uncore counter, W | 0.6 | 0.7–0.8 | 2.0 |
| Processor package power, W | 8.6 | 8.8–8.9 | 10.3–11.2 |
| Graphics time of the player, % | 12–13 | 18 | 43–44 |
| Graphics time of the compositor, % | 7 | 5 | 10 |
| Graphics memory of the player, MiB | 188 | 374 | 432 |
| Player CPU, % of a core | 9.8–9.9 | 24.4 | 6.4–6.5 |
| Player memory (PSS), MiB | 67–70 | 108–111 | 161–163 |
| Compositor CPU, % | 8.8–8.9 | 6.3–7.2 | 14.0–14.1 |
| Different frames per second | 59.9–60.0 | 59.0–59.2 | 50.6–51.5 |
| Frames sent per second | 59.9–60.0 | 59.0–59.2 | 50.6–51.5 |
| Frames sent in the worst second | 59–60 | 58 | 46 |
| Frame interval, p99, ms | 17.2–20.8 | 22.3–22.4 | 36.2–36.4 |

### Animated Forest Snow 4k

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.23 | 2.24–2.27 | 0.48–0.67 |
| Start, warm caches, s | 0.21–0.25 | 2.25–2.27 | 0.52–0.55 |
| Processor package power over idle, W | 0.6–1.0 | 0.2–0.7 | 6.0–7.7 |
| of it the CPU cores, W | -0.3–0.1 | -0.7–-0.2 | 3.0–4.5 |
| of it the uncore counter, W | 0.2 | 0.2 | 1.2 |
| Processor package power, W | 7.3–7.4 | 6.9–7.1 | 12.7–14.1 |
| Graphics time of the player, % | 4 | 5 | 25–26 |
| Graphics time of the compositor, % | 4 | 3 | 12 |
| Graphics memory of the player, MiB | 318 | 471 | 527–530 |
| Player CPU, % of a core | 8.1–8.2 | 11.9–12.1 | 46.8–53.3 |
| Player memory (PSS), MiB | 100–103 | 114–120 | 288–330 |
| Compositor CPU, % | 5.5–5.6 | 4.7 | 14.4–14.8 |
| Different frames per second | 30.0 | 30.0 | 30.1–30.6 |
| Frames sent per second | 30.0 | 30.0 | 55.5–55.9 |
| Frames sent in the worst second | 30 | 29 | 49–54 |
| Frame interval, p99, ms | 34.0–34.1 | 34.1–34.3 | 32.8–36.2 |

### black_clock

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 0.48–0.57 | – | 0.51–0.64 |
| Start, warm caches, s | 0.47–0.51 | – | 0.41–0.58 |
| Processor package power over idle, W | 3.2–3.3 | – | 7.7–7.9 |
| of it the CPU cores, W | 2.2–2.3 | – | 4.4–4.7 |
| of it the uncore counter, W | 0.6 | – | 1.4 |
| Processor package power, W | 9.6–10.0 | – | 14.3–14.4 |
| Graphics time of the player, % | 19–21 | – | 37 |
| Graphics time of the compositor, % | 8 | – | 7 |
| Graphics memory of the player, MiB | 568–576 | – | 966–970 |
| Player CPU, % of a core | 33.4–39.4 | – | 67.1–68.0 |
| Player memory (PSS), MiB | 452–463 | – | 748–810 |
| Compositor CPU, % | 4.9–5.4 | – | 9.6–10.2 |
| Different frames per second | 39.0 | – | 20.1–20.3 |
| Frames sent per second | 39.0 | – | 40.2–40.6 |
| Frames sent in the worst second | 36–37 | – | 37 |
| Frame interval, p99, ms | 310.5–319.9 | – | 43.3–43.7 |

### Hexagon New

Runs: 2 / 2 / 2.

| Measure | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| Start, empty caches, s | 1.43–1.47 | – | n/s |
| Start, warm caches, s | 1.50–1.63 | – | n/s |
| Processor package power over idle, W | 15.1–18.1 | – | n/s |
| of it the CPU cores, W | 2.6–3.0 | – | n/s |
| of it the uncore counter, W | 11.4–13.9 | – | n/s |
| Processor package power, W | 21.4–24.0 | – | n/s |
| Graphics time of the player, % | 97 | – | n/s |
| Graphics time of the compositor, % | 2 | – | n/s |
| Graphics memory of the player, MiB | 808–904 | – | n/s |
| Player CPU, % of a core | 58.8–62.7 | – | n/s |
| Player memory (PSS), MiB | 439–440 | – | n/s |
| Compositor CPU, % | 7.7–8.4 | – | n/s |
| Different frames per second | 16.1–17.2 | – | n/s |
| Frames sent per second | 16.1–17.2 | – | n/s |
| Frames sent in the worst second | 13 | – | n/s |
| Frame interval, p99, ms | 103.4–110.3 | – | n/s |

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

- **Computer:** Ryzen 5 2600, 16 GB RAM, GeForce RTX 4070 SUPER (driver 620.85.02), Linux 7.3.8, from 2026-12-24 on Linux 7.4.0; monitor 2560×1440 at 180 Hz
  under niri. Virtual outputs: KWin 6.8.4 `--virtual`, 2560×1440 at 180 Hz each.
- **Laptop:** Core Ultra 9 285H, 32 GB RAM, Arc 140T graphics (i915, Mesa 26.3.2), Linux 7.3.8, niri; performance power profile, unchanged brightness.
- **Three series:** the tables of one monitor and of the laptop are from 2026-12-25: Wallarium 0.2.0 and the two others in turn, in one night. The two virtual outputs and the runs without a limit are older:
  Waywallen and linux-wallpaperengine from the morning of 2026-12-23, Wallarium alone from the evening of 2026-12-24 as build c5393f25. In between the system was updated (kernel, Mesa and the packages of
  the graphics driver), so watts of those tables cannot be compared between the players. DOOM Visualizer: all players on 2026-12-24.
- **Watts of different days differ even for the same files:** over idle, Waywallen took 1.8–1.9 W on the video on 2026-12-23 and 7.5–8.2 W on 2026-12-25. So watts are compared here only between runs taken in turn.
- **Versions:** Wallarium 0.2.0, the released archive, with CEF 158.0.7; Waywallen 0.7.2 with open-wallpaper-engine 0.4.3, official release files;
  linux-wallpaperengine a0ddce5, a Release build as its README advises, packaged for Arch.
- **Settings:** 60 fps limit (the default is 30 in all three), sound off, audio analysis off except in the stress test, transitions off in Waywallen, an empty
  profile for each player. linux-wallpaperengine runs both monitors from one process.
- **Order:** idle, A, B, C, idle, and the other way round in the next pass; 10-second windows, 30-second ones on the laptop. On 2026-12-25 every pass went over all five wallpapers; black_clock had four
  runs and Hexagon New, which draws at random, eight. Each table names its runs, and all of them are counted. A run starts only on a quiet computer; a run disturbed by other
  programs is repeated.
- **Start:** from launching the player with a saved wallpaper to a frame with real content, seen from the compositor; first with empty
  caches, then again. Files were already in the disk cache. On two monitors it is the later one. The window begins 8 s after it.
- **Load:** board power, clocks and GPU load from NVML; CPU from the player's control group; memory as PSS of all its processes. The card
  changes its clock, so GPU percent says little; load × clock does better.
- **Load on the laptop:** power from the RAPL counters of the processor (package; the uncore counter rises with the load of the built-in graphics). On an ordinary system only root may read them; here they had been
  opened by hand. Graphics time and memory come from the counters the driver keeps for each process. Some background services of this laptop restart all the time, up to 28 % of a core in all runs alike.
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
