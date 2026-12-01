# niri EventStream recordings

Recorded with `niri msg --json event-stream` on niri 26.04 (8ed0da4), one output
`eDP-1` at 2304x1440 logical (scale 1.25), gaps 12, top panel. Each line is
`{"t_ms": <ms since subscribe>, "event": <one EventStream event>}`; the initial
`{"Ok":"Handled"}` reply is not included.

Removed before commit: window titles, pids, cast/screenshot/keyboard-layout
events; `app_id` values are replaced by stable `app-N` labels.

Used by `crates/wlr-app/tests/manager/desktop_visibility.rs` (visibility detector replay).

| File | What happens |
|---|---|
| `transient-windows.jsonl` | Active workspace with four half-width columns; short-lived windows (no app id) open as column 5 and close again; an inactive workspace window changes repeatedly (title updates). 25 min |
