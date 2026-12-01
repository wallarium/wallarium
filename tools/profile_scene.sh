#!/bin/bash
# CPU profile with symbols of our release engine on one scene (backlog 32).
#
#   tools/profile_scene.sh [options] SCENE
#
# SCENE: heavy (1888636115) | script (3122339805 local copy without video, built
# once by tools/scene_novideo_copy.py) | video (1960285432, 1080p mp4) | a
# Workshop id | an absolute project directory.
#
# Options:
#   --seconds N      profiled window (default 60)
#   --warmup S       not profiled after start: loading, shader compile (default 10)
#   --mode M         preview (default; 1920x1080 window with shader and script
#                    workers as child processes) | cell (headless `bench cell
#                    --topology window` on SimDisplay 1920x1080@120; in-process
#                    shaders, loads only scenes without image effects, e.g. heavy)
#   --fps F          frame cap (default 30)
#   --call-graph C   fp (default; release has frame pointers, decision
#                    perf/release-profile-settings) | dwarf (16 KiB stacks, large data)
#   --freq HZ        sampling frequency (default 999)
#   --bin-dir D      release binaries (default <checkout>/target/release)
#   --out D          output directory (default artifacts/profile/<scene>-<time>)
#
# How: the engine runs as the workload of `perf record` (-e cycles:u, -g, --inherit
# by default), so every child it forks (wlr-shader-worker, wlr-script-worker, the
# audio helper) is profiled too; video decode is ffmpeg in-process. `-D` skips the
# warm-up. The engine ends itself by --duration; nothing is killed by name.
# Isolation: own XDG_RUNTIME_DIR (mktemp), WAYLAND_DISPLAY as an absolute socket
# path, PULSE_SERVER pointing nowhere and --audio-volume 0. The live service,
# manager, state dir and discovery are not touched.
#
# Outputs in --out: perf.data, report-self.txt and report-children.txt (top 50),
# report-comm.txt (by process), stacks.folded, flamegraph.svg (only when
# inferno-flamegraph or flamegraph.pl is in PATH), summary.txt (symbol check:
# share of [unknown] and of samples in our crates), meta.txt, engine.log.
#
# perf: $PERF or `perf` in PATH. Needs kernel.perf_event_paranoid <= 2 for user
# space of own processes (cycles:u); no root. Each run is one heavy command: wrap
# it in tools/heavy.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORKSHOP=$HOME/.local/share/Steam/steamapps/workshop/content/431960
ASSETS=${WLR_ASSETS:-$HOME/.local/share/Steam/steamapps/common/wallpaper_engine/assets}
NOVIDEO=${WLR_NOVIDEO_DIR:-$ROOT/artifacts/profile/3122339805-novideo}

seconds=60 warmup=10 mode=preview fps=30 callgraph=fp freq=999
bindir=$ROOT/target/release out=

usage() { sed -n '2,40p' "$0" >&2; exit 2; }
while [ $# -gt 0 ]; do
    case $1 in
        --seconds) seconds=$2; shift 2 ;;
        --warmup) warmup=$2; shift 2 ;;
        --mode) mode=$2; shift 2 ;;
        --fps) fps=$2; shift 2 ;;
        --call-graph) callgraph=$2; shift 2 ;;
        --freq) freq=$2; shift 2 ;;
        --bin-dir) bindir=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        -h|--help) usage ;;
        --*) echo "unknown option $1" >&2; usage ;;
        *) break ;;
    esac
done
[ $# -eq 1 ] || usage
scene=$1

case $scene in
    heavy) name=1888636115; project=$WORKSHOP/1888636115 ;;
    video) name=1960285432; project=$WORKSHOP/1960285432 ;;
    script)
        name=3122339805-novideo; project=$NOVIDEO
        if [ ! -f "$project/scene.json" ]; then
            mkdir -p "$(dirname "$project")"
            python3 -I "$ROOT/tools/scene_novideo_copy.py" "$WORKSHOP/3122339805" "$project"
        fi ;;
    /*) name=$(basename "$scene"); project=$scene ;;
    *[!0-9]*|'') echo "bad scene $scene" >&2; usage ;;
    *) name=$scene; project=$WORKSHOP/$scene ;;
esac
[ -f "$project/project.json" ] || { echo "no project.json in $project" >&2; exit 1; }

case $callgraph in
    fp) cg=(--call-graph fp) ;;
    dwarf) cg=(--call-graph dwarf,16384) ;;
    *) echo "--call-graph fp|dwarf" >&2; exit 2 ;;
esac

PERF=${PERF:-$(command -v perf || true)}
if [ -z "$PERF" ]; then
    echo "perf not found: install it (sudo pacman -S perf) or set PERF=/path/to/perf" >&2
    exit 1
fi
paranoid=$(cat /proc/sys/kernel/perf_event_paranoid)
if [ "$paranoid" -gt 2 ]; then
    echo "kernel.perf_event_paranoid=$paranoid: user profiling needs <= 2 (root: sysctl kernel.perf_event_paranoid=2)" >&2
    exit 1
fi

engine=$bindir/wallarium
for b in wallarium wlr-shader-worker wlr-script-worker; do
    [ -x "$bindir/$b" ] || { echo "missing $bindir/$b; build: tools/heavy.sh cargo build --release -p wlr-app -p wlr-script -p wlr-shader-worker --features wlr-app/bench" >&2; exit 1; }
done

[ -n "$out" ] || out=$ROOT/artifacts/profile/$name-$mode-$(date +%Y%m%dT%H%M%S)
mkdir -p "$out"
out=$(cd "$out" && pwd)

# Isolated runtime: own XDG_RUNTIME_DIR, absolute Wayland socket, no sound server.
case ${WAYLAND_DISPLAY:-} in
    /*) wayland=$WAYLAND_DISPLAY ;;
    '') wayland= ;;
    *) wayland=${XDG_RUNTIME_DIR:?}/$WAYLAND_DISPLAY ;;
esac
runtime=$(mktemp -d "${TMPDIR:-/tmp}/wlr-profile.XXXXXX")
chmod 700 "$runtime"
trap 'rm -rf "$runtime"' EXIT

total=$((warmup + seconds))
case $mode in
    preview)
        [ -S "$wayland" ] || { echo "preview needs a Wayland socket (WAYLAND_DISPLAY)" >&2; exit 1; }
        cmd=("$engine" preview "$project" --assets "$ASSETS" --size 1920x1080
             --fps "$fps" --duration "$total" --audio-volume 0
             --shader-worker "$bindir/wlr-shader-worker" --script-worker "$bindir/wlr-script-worker") ;;
    cell)
        cmd=("$engine" bench cell --topology window --scene "$project" --presentation source
             --warmup 0 --window "$total" --output "120:$fps" --assets "$ASSETS"
             --script-worker "$bindir/wlr-script-worker") ;;
    *) echo "--mode preview|cell" >&2; exit 2 ;;
esac

{
    echo "date: $(date -Iseconds)"
    echo "scene: $scene -> $project"
    echo "mode: $mode fps=$fps warmup=${warmup}s profiled=${seconds}s call-graph=$callgraph freq=$freq"
    echo "commit: $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "engine sha256: $(sha256sum "$engine" | cut -d' ' -f1)"
    echo "perf: $("$PERF" --version) ($PERF)"
    echo "perf_event_paranoid: $paranoid; kptr_restrict: $(cat /proc/sys/kernel/kptr_restrict)"
    echo "kernel: $(uname -r); loadavg: $(cat /proc/loadavg)"
    echo "command: ${cmd[*]}"
} > "$out/meta.txt"

echo "profiling $name ($mode) for ${seconds}s after ${warmup}s warm-up -> $out" >&2
env XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY="$wayland" PULSE_SERVER=unix:/nonexistent \
    "$PERF" record -e cycles:u -F "$freq" -g "${cg[@]}" -D $((warmup * 1000)) \
    -o "$out/perf.data" -- "${cmd[@]}" > "$out/engine.log" 2>&1 || {
        status=$?
        echo "perf record / engine exited with $status; see $out/engine.log" >&2
        tail -20 "$out/engine.log" >&2
        exit "$status"
    }
echo "loadavg after: $(cat /proc/loadavg)" >> "$out/meta.txt"

report() { "$PERF" report -i "$out/perf.data" --stdio --no-header "$@" 2>/dev/null; }
# Top 50 by self and by children (inclusive); per-process split.
report --no-children --sort comm,dso,sym -g none --percent-limit 0 | grep -v '^#' | grep -v '^$' | head -50 > "$out/report-self.txt"
report --children --sort sym -g none --percent-limit 0 | grep -v '^#' | grep -v '^$' | head -50 > "$out/report-children.txt"
report --no-children --sort comm -g none | grep -v '^#' | grep -v '^$' > "$out/report-comm.txt"

# Folded stacks (inferno-collapse-perf if present, else the same format by awk).
if command -v inferno-collapse-perf >/dev/null; then
    "$PERF" script -i "$out/perf.data" 2>/dev/null | inferno-collapse-perf > "$out/stacks.folded"
else
    "$PERF" script -i "$out/perf.data" -F comm,ip,sym 2>/dev/null | awk '
        function flush() { if (n) { s = comm; for (i = n; i >= 1; i--) s = s ";" st[i]; c[s]++ } n = 0 }
        /^[^ \t]/ { flush(); comm = $1; next }
        /^[ \t]+[0-9a-f]+ / { sym = $2; for (i = 3; i <= NF; i++) sym = sym " " $i; sub(/\+0x[0-9a-f]+$/, "", sym); gsub(/;/, ":", sym); st[++n] = sym; next }
        /^$/ { flush() }
        END { flush(); for (s in c) print s, c[s] }' | sort > "$out/stacks.folded"
fi
if command -v inferno-flamegraph >/dev/null; then
    inferno-flamegraph --title "$name $mode ${seconds}s" < "$out/stacks.folded" > "$out/flamegraph.svg"
elif command -v flamegraph.pl >/dev/null; then
    flamegraph.pl --title "$name $mode ${seconds}s" "$out/stacks.folded" > "$out/flamegraph.svg"
fi

# Symbol check: samples whose leaf is [unknown], and samples in our crates (wlr_*).
awk '{ n = $NF; $NF = ""; total += n; k = split($0, f, ";"); leaf = f[k]; sub(/ +$/, "", leaf)
       if (leaf ~ /unknown/) unk += n
       if ($0 ~ /wlr_[a-z_]+::/) ours += n }
     END { if (!total) total = 1
           printf "samples: %d\nleaf [unknown]: %.1f%%\nstacks through wlr_* crates: %.1f%%\n", total, 100*unk/total, 100*ours/total }' \
    "$out/stacks.folded" > "$out/summary.txt"
grep -c 'wlr_[a-z_]*::' "$out/report-self.txt" | sed 's/^/wlr_* rows in top-50 self: /' >> "$out/summary.txt" || true
cat "$out/summary.txt" >&2
echo "done: $out" >&2
