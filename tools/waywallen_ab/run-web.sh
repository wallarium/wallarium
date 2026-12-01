#!/usr/bin/bash
# origin-run-h-web.sh of 2026-11-23 with the bin dir, CEF runtime and project as
# arguments: one `background` per output, 30 FPS, muted, presentation source.
# Stops only the PIDs it started.
set -u
prefix=$1
bin=$2
runtime=$3
project=$4
pids=()
cleanup() {
  local pid
  for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
  for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
for monitor in eDP-1 HDMI-A-1; do
  "$bin/wallarium" background "$project" --monitor "$monitor" --duration 90 --fps 30 \
    --mute --presentation-mode source --web-helper "$bin/wlr-cef-helper" --web-runtime "$runtime" \
    >"${prefix}-${monitor}-wayland.log" 2>&1 < /dev/null &
  pids+=("$!")
done
wait -n "${pids[@]}"
