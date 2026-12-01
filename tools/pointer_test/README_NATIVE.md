# Native pointer pipeline successor — source-only

This adds `native_driver.py`, `ledger_model.py` and `test_native_cpu.py` without
altering the four-file client/build/fake-server parent. All new controls,
including imports/dry-run, CPU tests, nested registry/input, GPU and native
trials had yet to run when documented. The operator reserves native input
separately and is responsible for the run.

## Inputs and CPU command

The driver consumes one private JSON (at most1MiB). All paths must be absolute,
all hashes actual SHA256; `engine`, `helper`, `client`, `niri`, `ffmpeg` and
`client_cpu_receipt` use `{ "path": "/ABS/...", "sha256": "64hex..." }`.
Other fields are:

```json
{
  "version": 1,
  "engine": {"path": "/ABS/engine", "sha256": "..."},
  "helper": {"path": "/ABS/wlr-cef-helper", "sha256": "..."},
  "client": {"path": "/ABS/pointer-build/pointer-client", "sha256": "..."},
  "niri": {"path": "/usr/bin/niri", "sha256": "..."},
  "ffmpeg": {"path": "/usr/bin/ffmpeg", "sha256": "..."},
  "runtime": {"path": "/ABS/runtime", "libcef_sha256": "..."},
  "assets": "/ABS/accepted-assets-root",
  "protected_state": "/ABS/immutable-protected-wallpaper-state.json",
  "client_cpu_receipt": {"path": "/ABS/pointer-build/cpu-receipt.json", "sha256": "..."},
  "fixture": {
    "path": "/ABS/sealed-pointer-source/crates/wlr-web/tests/fixtures/pointer",
    "sha256": {"index.html": "...", "ledger.js": "...", "new.html": "..."}
  }
}
```

The accepted client CPU receipt must bind the matching client ELF and its
adjacent successful build receipt. The driver validates those content hashes,
binary/runtime inputs and fixture source before execution and after cleanup.
Actual helper ELF/scope/maps are observed through the existing manager helper;
the executable `/runtime/libcef.so` mapping must match the expected runtime
file's device/inode, not just contain a plausible name. Driver/model and reused
manager/audio/desktop helper SHA values are recorded before/after too. The
operator must verify that the engine and helper ELFs were compiled from the
matching Common, App, and Web sources. An ELF hash alone does not establish this.

Pure geometry/pixel tests (no native driver import, proc/IPC/display access):

```text
/usr/bin/python3 tools/work_run.py cpu -- tools/dev /usr/bin/python3 -I tools/pointer_test/test_native_cpu.py
```

These independently construct literal cells and check full RGBA length/pixels,
fault/truncation/unused words/trusted event values, edge order/buttons/client/page/
offset coordinates, strict extra-event refusal, bounded prefix and known
occlusion hover rows. Geometry tests exercise actual used window/output identity
and reject wrong owner/content origin, scale1.25 and nonfinite layout values.
They do not emulate a compositor or duplicate App fractional input admission.

## One future reserved native command

```text
/usr/bin/python3 tools/work_run.py native -- tools/dev /usr/bin/python3 -I tools/pointer_test/native_driver.py --inputs /ABS/private-inputs.json --output /ABS/new-private-evidence --run
```

Confirm the runner class and arguments for the reserved test window. Omitting `--run`
only validates source input paths/hashes/receipts, with no registry connection.
The `-I` import path is anchored to the frozen repository tools directory and
the literal model is loaded by explicit file spec. No default-display helper
or new external Python dependency is introduced.

The native supervisor is reused from `audio_daily_probe.wait_supervisor`; the
probe reuses `manager_probe.Probe.start_nested/tick`, protected snapshots,
descendant/scope ownership and cleanup. It does not run the manager's own test
scenario. A125s aggregate bound and shared finite cleanup apply. Every spawned
command is journaled before waiting. First input/source/geometry/pixel failure
ends the whole trial; input is never retried. Only screenshots may poll a
bounded readiness predicate. Only complete uniform opaque startup clears can
wait for authored content; malformed ledger/identity/geometry errors fail.

## Stages and actual pixel oracle

The first recipe deliberately supports one observed output at scale1, origin0,
physical screenshot extent equal to logical extent, each at least384 and at
most16384, total RGBA at most64MiB. Other scales fail explicitly before input;
the accepted direct Web pointer tests cover fractional geometry separately.
This is not a silent DPR approximation.

1. Copy the three accepted ledger fixture files exactly into a private project,
   add `{"type":"web","file":"index.html"}`. Start own nested niri (no
   `--session`), and verify both new private socket peers against the newly
   spawned compositor PID/starttime/exe/pidfd. No host socket can be supplied
   as the injection target. The host endpoint is used only for the new nested
   compositor's outer window; no host focus/warp/input request is sent.
   Private config uses source-supported layout black background, winit output
   black backdrop and compositor animations off; its exact bytes/hash are
   recorded. This is a process-local config value, not a shared helper/default
   edit. Existing niri validate is the first future setup check. Exact output
   name must be winit. Only an observed uniform opaque black or fixture-blue
   startup clear can wait for authored pixels; arbitrary backdrop colors are
   not treated as readiness. Pinned source: niri8ed0da44
   `niri-config/src/layout.rs`, `niri-config/src/output.rs` and
   `resources/default-config.kdl`; actual validation is NOT_RUN.
2. **Preview first**: fresh20s engine, explicit `--pointer on`, mute/no analysis
   source, accepted helper/runtime. Pin the sole Window.pid to the actual
   spawned engine. Fullscreen that ID only through private niri IPC, then
   verify observed tile position + window offset, actual window_size and
   logical output; content must equal the full output. No decoration offset
   is guessed. A baseline screenshot must decode literal content. Park with
   two different in-view moves and wait for the corresponding actual ledger,
   then move to(32,48) and complete BTN_LEFT click once.
3. **Exposed Background** next: fresh own full-output engine with `--pointer on`;
   same baseline→park→single click→literal screenshot checks. Helper lifetime,
   actual source geometry and output must stay stable across captures.
4. Keep that Background alive. A separate own fullscreen interactive Preview
   of the same fixture occludes it. Its trusted DOM ledger/pixels must prove
   the click reached the foreground. Retire only the occluder and repeatedly
   capture revealed Background for at least0.7s and at least2 completed captures,
   within5s. Every Background ledger must preserve the old prefix and add no
   Down/Up/Click. Only explicit known Leave/move rows at(32,48), with exact
   target/page/offset/buttons, may reflect map/unmap; all rows are saved. This
   negative proves no background click edges in that window, not zero hover
   around occluder mapping.
5. Fresh **Background with `--pointer off`**: baseline ledger must have zero events.
   Send the same bounded move/click through the private protocol, then inspect
   every capture for at least0.7s / at least2 captures, maximum5s. Any DOM event
   fails. Actual observation duration/count are recorded, not inferred from
   an initial unchanged frame.

No baseline is a blind sleep. The positive click suffix is exactly native
mousemove/down/up/click; trusted=1, client/page(32,48), targetA, offset(16,16),
Down buttons1, Up/click buttons0. No optional unexplained event is discarded.
Fixture DOM handlers alone write the ledger; no dispatchEvent/JS input source.
An asynchronous native behavior differing from this source expectation is a
first failure to retain and analyze, not permission to broaden the oracle.

Screenshots use the reused explicit `--show-pointer false` action and pinned
ffmpeg with one decoder thread. Every pixel in each4x4 cell must be literal
opaque black/white; all surface pixels outside256x192 must be literal opaque
RGB(19,79,157). Header geometry/DPR/count/trusted rows and unused bits are checked.
Screenshot PNGs, decoded RGBA, hashes, observed helper/layout and complete ledger
remain separate artifacts. Capture count64, logs/file count and256MiB aggregate
evidence threshold bound the trial; hitting any cap is failure. This is composed
CEF→GPU/compositor screenshot proof, not direct GPU readback or scanout timing.

## Honest evidence and cleanup boundaries

Client `actions_marshaled` / `actions_sync_completed` only describe client/server
progress. Driver DOM+pixel verdict is separate. No actual Common event trace is
collected. CLI screenshots cannot distinguish ordinary OnPaint from the one
startup NoListener snapshot; the separate direct API oracle's activation fence
retains that narrower proof. No production API/logging change is added here.

Host process/wallpaper/protected-state and endpoint isolation are checked. Niri
has no passive host cursor-position IPC, so **actual unchanged host cursor
position is NOT_OBSERVED**, not asserted. Source-level no-warp/no-host-input plus
owned endpoints are evidence of isolation; independent visual observation can
be added by the operator without inventing a numeric cursor sample.

After any partial Down or other failure the entire nested compositor is retired,
not reused. Per-phase cleanup uses only discovered owned process/scope pins;
cleanup failures preserve original ownership for final cleanup. All descendants
and both private endpoints are checked before private runtime removal. Protected
state/binary/source/fixture/receipt hashes are checked after cleanup. A failed
cleanup cannot become native PASS, even if outer supervisor later cleans it.
