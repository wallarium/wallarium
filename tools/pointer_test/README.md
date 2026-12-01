# Private nested-compositor pointer test client

Build, fake-server CPU controls, registry inspection, real input, and native
integration had yet to be run when documented.
No Cargo, production Web/App/platform source, dependency, default configuration
or installed package is changed.

This is a test-only Linux/Wayland 1.26 client, not a global input tool. The caller
must own a freshly spawned **private nested niri**, retain its PID/starttime/exe
and pidfd, and supply that exact identity. The identity gate proves connection
to the supplied process; it cannot establish that a caller-supplied niri is
nested rather than the host. Supplying host compositor identity is forbidden.

## Exact interface and limits

Eight required options in this order, no environment fallback:

```text
pointer-client --socket /absolute/private/runtime/wayland-N \
  --pid OWNED_PID --start OWNED_PROC_STARTTIME --exe /canonical/path/to/niri \
  --width LOGICAL_WIDTH --height LOGICAL_HEIGHT --deadline-ms 2000 \
  --events move:32:48,down,up
```

The batch is fully validated before opening any socket. Only `move:X:Y`, `down`
and `up` exist, with at most64 actions /4096 ASCII bytes. Down needs a prior move,
edges must alternate and the batch must end released. Coordinates are integer,
strictly interior logical positions: `0<X<width`, `0<Y<height`. Extents are2..16384,
deadline100..5000ms. No keyboard, scroll, relative motion, host warp, evdev/uinput,
focus, output association, installation or privileged operation exists.

Socket path must be canonical absolute with no symlink component, owned by the
caller in an owned0700 parent. Socket and parent inode/UID are checked before and
after connect. A pidfd, `/proc` starttime and canonical executable path/inode pin
the supplied process. `SO_PEERCRED` on the **single connected FD** must match;
that exact FD is transferred to `wl_display_connect_to_fd` (including its
failure ownership), with no check/reconnect. No `wl_display_connect` is used.

Require exactly one seat and one output, v2 virtual-pointer manager and v2
xdg-output manager. The sole `wl_output` is passed to xdg-output; complete logical
position/size/done/name must be received, position must be(0,0), and size must
exactly match the supplied extents. Metadata length, globals(512), buffers(64KiB),
process identity and time are bounded. Size/name changes, relevant global
removal, second seat/output or missing pointer capability fail. The virtual
pointer is created with the selected seat and **output=None**, matching the
single-output winit mapping rather than its render transform. The name is bounded
and associated by the xdg-output object, not guessed from physical monitor data.

One monotonic deadline covers identity checks, connect, registry, logical output,
flush and all actions. Nonblocking FD + prepare/read/cancel/poll/sync avoid
blocking `wl_display_roundtrip`; a hard real timer bounds unexpected library
blocking too. Every input action has a frame and a bounded sync. Callbacks and
each subsequent action recheck identity/current observed registry state. This
does not promise omniscient detection of a compositor change racing the last
check. Any failure after partial Down requires the caller to tear down the **entire
owned nested compositor**: disconnect/device destruction is not asserted to
release a held button safely. Never continue another trial on that compositor.

Output distinguishes `actions_marshaled` (may not have reached the socket) from
`actions_sync_completed` (server sync returned). Neither means App dispatch,
trusted DOM input, authored pixels, scanout or host-pointer isolation. Hard
deadline exit124 may have no final JSON; exit1 is operational rejection, exit2
is complete input validation failure. Signals and exit125 are not expected PASS.

## CPU commands

Run from the frozen source checkout using a new absolute private output path:

```text
/usr/bin/python3 tools/work_run.py cpu -- tools/dev /usr/bin/python3 -I tools/pointer_test/build.py --output /ABS/PRIVATE/pointer-build
/usr/bin/python3 tools/work_run.py cpu -- tools/dev /usr/bin/python3 -I tools/pointer_test/test_cpu.py --client /ABS/PRIVATE/pointer-build/pointer-client --receipt /ABS/PRIVATE/pointer-build/cpu-receipt.json
```

`build.py` invokes installed scanner/compiler/pkg-config only, never the client.
It pins both cached XML SHA256 values, copies XML into the fresh private output,
generates private C/headers there and records exact argv, tool/library/header and
source hashes before/after. Generated files are not vendored. Each build child
has a30s limit and2MiB diagnostic cap, owned process group and retained logs.
No package lookup/install or Cargo resolution is involved.

CPU controls open only their own temporary fake Unix server, never a compositor.
They cover invalid whole batch/outside/small extents/unbalanced/65 actions/number
overflow, missing explicit socket, env fallback refusal, wrong peer, wrong
starttime/executable and an accepted peer that stalls registry. Parse cases must
exit2 without connections; identity failures exit1, wrong peer gets no Wayland
bytes; registry stall exits1 or124 within a bounded wall interval. Its wire may
contain only display get_registry/sync, never pointer/global binds. Signal crashes
cannot count as rejection. Failure receipts preserve completed cases.

## Separate native recipe — NOT_RUN, no complete integration runner supplied

1. The caller retains protected host compositor/engine identities, desktop state and
   host-pointer baseline. Reuse owned nested setup in `tools/manager_probe.py`
   and socket ownership checks in `tools/audio_daily_probe.py`, private0700
   runtime/config, no `--session`. Clear inherited WAYLAND_SOCKET, DISPLAY,
   NIRI_SOCKET and NIRI_CONFIG as those helpers prescribe. Retain only this
   freshly spawned niri PID/starttime/exe/pidfd and both private endpoint peers.
   Caller derives expected logical dimensions from that owned compositor's
   actual single-output metadata; the client independently checks xdg-output.
2. Stage a new private project with `project.json` exactly
   `{"type":"web","file":"index.html"}`. Copy and hash the accepted pointer
   fixture `crates/wlr-web/tests/fixtures/pointer/{index.html,ledger.js,new.html}`
   from its sealed source, without rewriting scripts. Use the matched coherent
   Common/App/Web engine tuple and explicit SurfaceLocal policy. No host socket
   or default policy alteration. Pointer source/client alone does not supply
   those compiled components or prove their composition.
3. Start with an exposed, unoccluded full-output Background so logical global
   coords equal local CSS coords; prove actual native surface bounds/scale first.
   For Preview separately, record actual surface content origin/decorations and
   map global logical input to local coords explicitly. Do not guess offsets or
   multiply by DPR. Require a settled baseline ledger from rendered pixels,
   excluding compositor cursor overlays, before sending input. No sleep is a
   readiness oracle.
4. Invoke the client with the exact private socket/owned identity and observed
   logical extents. A simple A click is local(32,48), inside A's CSS rectangle
   left16..79/top32..111. Ledger is top-left256x192 with4CSSpx literal cells and
   pointer-events:none. Preserve separate evidence: client marshaled/sync counts;
   actual Common/App delivery if instrumented; trusted native DOM ledger events
   (client/page/offset/buttons/order); decoded actual rendered pixels/GPU output.
   No new screenshot/ledger decoder or Common tracing collector is implemented
   here: use a separately reviewed operator integration oracle before claiming
   this end-to-end acceptance. Protocol sync alone cannot satisfy it.
5. Include a negative control with `--pointer off` and a private occluding window. Requests
   should reach the foreground window rather than the wallpaper when occluded;
   host pointer/desktop must remain unchanged. These checks and screenshot
   cursor exclusion are future native requirements, not prepared CPU claims.
6. Bounded cleanup stops owned engine/client then private niri, checks process
   identities/scopes/socket absence and protected state. After any partial-input
   failure destroy the whole nested trial. Never signal host processes.

Source basis: `artifacts/types-web/pointer-ingress/nested-native-input-feasibility-20261115T204215Z.md`,
pinned niri8ed0da44 and XML inputs pinned in `build.py`. This test tool consciously
adds explicit nested-only input; it does not change upstream/default input policy
or certify pointer capability before actual native execution.
