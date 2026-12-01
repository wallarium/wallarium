#!/usr/bin/bash
# Original Wallarium player of the 2026-11-23 web A/B, started by
# origin-physical-web.py as run-h-web. Nothing in the repository calls it;
# run-web.sh is the maintained copy that run.py uses.
set -u
prefix=$1
bin="$(cd "$(dirname "$0")/../.." && pwd -P)/target/release"
runtime="$HOME/.local/share/wallarium/runtime/cef135-135.0.17"
project="$HOME/.local/share/Steam/steamapps/workshop/content/431960/2239404078"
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
