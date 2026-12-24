# wlr-web

A limited offline HTML/CSS/JavaScript renderer using an explicitly selected CEF158
runtime and a separate owned helper process. Actual `OnPaint` callbacks supply owned
CPU frames to the shared wgpu uploader. No browser is bundled, downloaded by the
engine, or attached to a user profile.

## CEF project rendering

`CefInstance::launch_project(&CefConfig, WebAssets, Viewport)` consumes a securely opened
asset root, starts a mandatory capped user scope, and mounts that exact directory
file descriptor read-only. Renaming or replacing its original path does not redirect
asset access. A bounded HTTP server serves the project only inside the private network
namespace; no host HTTP port is opened. The first delivered frame follows the authored
main-document load, including legitimately black documents.

A `CefInstance` owns the helper process tree and the browser pages of one wallpaper, its
views. The launch opens `CefViewId::FIRST`; `create_view(viewport)` opens another page of
the same project on either frame path (at most `CEF_MAX_VIEWS`, five, views hold places, a
closed view's place frees once its browser is gone) and returns its number, never reused in the
instance; `close_view(id)` closes one, never the last, and only after its held paint
was returned. Process-wide operations (`poll_audio`, user properties, media, spectrum,
recovery, `stop`) are `CefInstance` methods; property and media updates reach every view,
spectrum levels are shared by all views, and one view is heard: the first after launch
and recovery; closing the heard view first moves the sound to the open view numbered
lowest, and `poll_audio` then continues with a new PCM generation. A page is
reached by number through borrowed handles: `view(id)` returns a `CefView` for observed
page state (`generation`, `document_state`, `activation_state`, `pointer_target`,
`paint_update_waiting`, `browser_activity`, `user_property_state`) and `view_mut(id)`
returns a `CefViewMut` for page actions (`poll_frame`, `recycle_paint`, `resize`,
`resize_viewport`, `request_browser_activity`, `inject_pointer`, `cancel_pointer`); both
are `None` for a view that is not open, and `view_ids()` lists the open ones. Servicing
any view files the statuses and frames of every view, so each view's waiting state is
current whichever is polled next. Recovery recreates the instance with one view,
`CefViewId::FIRST`.

On the DMA-BUF frame path every view has its own GPU slots at its own extent:
`GpuFrameSink::copy_in` names the view it copies for, a GPU paint's `GpuSlot` names its
view, and `GpuFrameSink::release_view` frees a closed view's slots once its browser is
gone. A failed GPU copy still moves the whole instance to the CPU frame path. The
browser's private display has one output that covers every view not closed yet.

`poll_frame()` returns `Pending`, an owned `OwnedPaint`, or `Stopped`. Each frame is
opaque, top-left, tightly packed BGRA8 with sRGB RGB, a monotonic sequence, viewport
generation, and elapsed callback timestamp. It contains raw pixels, without screenshot
or PNG transport.

Paint transport version3 sends an immutable full snapshot first, then one packed BGRA
bounding rectangle with an exact predecessor sequence. Callback damage is accumulated
across coalesced snapshots; two publications remain ordered and ACK tracked. Invalid
or skipped callback damage forces a subsequent full snapshot. The existing full
OnPaint copy and full GPU upload remain; this change reduces intermediate payloads.
The host applies damage to one retained full canvas. `OwnedPaint.pixels` is read only;
return every delivered paint using `CefViewMut::recycle_paint` after upload or discard.
The private token, rather than mutable diagnostic headers, identifies the owner and
base. Dropping or returning a foreign lease fails explicitly. A held final static
paint does not busy poll; queued successors permit staged replacement before upload.

Project paints also carry private `CefFrameIdentity` provenance. Observe
`CefView::document_state()` and accept prepared frames only for matching Ready
identity and sequence at least its `through_sequence`. A zero-FD Pending record precedes
new document pixels on the same ordered socket; the exact copied catch-up FULL
carries the Ready barrier and is returned in that same poll. This is helper context
association, not a renderer document ID for arbitrary untagged CEF OnPaint data.
The getter is cached observed state and does no IO. A held canvas blocks ordered
paint/control observation: return it when `paint_update_waiting()` is true, then
poll before prepare/activation. Polling with the old canvas still held preserves
the old observed state; there is no hidden two-FD queue or second canvas.
Fresh host sessions differ even before recovery. Legacy diagnostic paints return no identity.

User-property ingress is currently SOURCE WIP, not a runtime acceptance claim.
`CefConfig::with_user_properties(&PropertySnapshot)` declares initial delivery;
`update_user_properties` accepts a latest desired token and keeps the same authored
schema/keyset. Initial/replayed FULL and later changed-only `.value`/combo`.text`
use typed V8 data. Missing and null remain distinct. Declared bool numeric0/1 is
explicitly projected to false/true (compatibility inference, not Windows parity),
and a null declared bool to false, as upstream reads it;
other malformed bool values fail. General host keys/imported file URIs and directory
callbacks remain outside this phase. Nonempty file/directory values are Unsupported.
NoListener permits readiness0, retains FULL and retries at250/500/1000/2000ms coarse
backoff for delayed authored attachment. Only synchronous callback completion is
Applied; not Promise/async side effects or paint. A view's `user_property_state()` is a cached
independent ACK observation and cannot open paint Ready. The per-document paint
property axis stays0 until Applied, resets0 only for a strictly newer document, and
is monotonic within one document. A matching new Pending/P/Q FULL establishes the
new paint identity. Objects/array elements use nonconfigurable own data properties
to avoid prototype setters, a documented limited mutability difference. CPU/native
property controls are prepared but NOT RUN; see the web-properties task card.

Capped projects publish sealed immutable memfd files over a private SEQPACKET socket.
Two credits cover preparation, unsent publication, in-flight files
and partial host copies. ACK identity includes session epoch, credit and publication
serial; ACK follows copy/discard, before GPU upload. Each poll copies at most2MiB/2ms
in64KiB chunks. `needs_frame_service()` requests1ms service while copy/ACK/notice work
is pending; `poll_audio()` does not copy paints. Resize discards and ACKs old generations.
Fatal polling closes commands and retains native ownership without a synchronous reap.

Use `CefViewport::new([css_width, css_height], scale120)` with `launch_project_scaled`
and `resize_viewport` for requested DIP/device-scale geometry. CEF uses ceil(DIP×actual f32
scale):2304×1440@150 produces2880×1800;701×503@150 produces877×629. The physical budget
is8192 peraxis and16Mi pixels (64MiB/frame). No reduced CSS viewport is described as
full-size rendering. `fit_cef_viewport` remains a legacy1280×720 diagnostic helper.
`css_size()` is the requested GetViewRect DIP size. `dom_inner_size()` predicts
unzoomed integer `window.innerWidth/innerHeight`, including pinned Blink conversion:
odd701×503@150 reports702×503 while keeping877×629 physical pixels and DPR1.25.
This integer DOM metric is distinct from floating CSS layout dimensions; no JavaScript
metric override, zoom adjustment or ±1 test tolerance is applied. Divisible eDP geometry
2304×1440@150 reports2304×1440. The source chain is Chromium
[9ba7e609 AdjustInt](https://github.com/chromium/chromium/blob/9ba7e609d28c509a8ce9265c2247065d8d251173/third_party/blink/renderer/core/layout/adjust_for_absolute_zoom.h#L45)
and [imprecise integer conversion](https://github.com/chromium/chromium/blob/9ba7e609d28c509a8ce9265c2247065d8d251173/third_party/blink/renderer/core/css/css_primitive_value.h#L47).
Three CPU buffers plus two distinct memfds bound helper paint storage to5F:98.88MiB
at2880×1800,320MiB at the maximum. CEF memory and parent/GPU copies/staging are separate;
the1GiB scope does not cap the parent or GPU. No frame rate or efficiency gain is promised.
Configure an explicit
IANA timezone with `CefConfig::with_timezone`; the library default is UTC.

The supported profile currently covers opaque DOM/CSS/JavaScript animation and resize.
The audio listener and explicit local-media/WebAudio capture profile are described below.
Other General Wallpaper Engine properties, interaction, transparent
compositing, WebGL/GPU rendering, DRM, remote media and generic codec compatibility remain unsupported. Continuous
paint transport drops superseded pending frames under backpressure; it has no promised
frame rate. Installed SwiftShader/ANGLE diagnostics can remain even when valid CPU
paints arrive; GPU initialization is not claimed as working.

Per-session browser activity passed the original isolated CEF135 fixture assertions
(matched helper/test ELF, explicit runtime; 2026-11-17). Its PCM-quiet assertion
had a drain-before-check gap: whole PCM silence remains unproven pending the
strengthened packet-count oracle and a newly appointed matched test run.
Per-session browser activity passed its corrected isolated CEF135 fixture
(2026-11-17, actual8; matched test ELF, accepted production helper, explicit runtime).
Every returned Frame/PCM is checked against applied pause; early-paused bootstrap
and the 900ms quiet loop expose no PCM packets. This supersedes the historical
actual7 drain-before-check oracle gap for this exact isolated scope.
This does not qualify App policy wiring, live/fullscreen behaviour, physical GPU
rendering or performance. `request_browser_activity` accepts the latest desired
`Active`/`Paused` state asynchronously. Keep servicing the session while transitions
are pending or paused, and use `browser_activity` for the applied state. Native page
lifecycle, renderer acknowledgement and output freshness are distinct from paint or
spectrum suppression. Activity alone does not change document/property identity;
elapsed Date/performance clocks are not rewritten.

After document readiness, the helper sends `applyGeneralProperties({fps: N})`
with the numeric FPS from `CefConfig`, validated to 1–60. It does not
promise delivery before the first paint or measured rendering FPS. Missing hooks
retry with bounded coarse backoff; successful General ACKs never reset/open Ready,
change user revisions or certify paint. New context/recovery replays; resize alone
does not repeat an Applied configuration.

CPU and native checks had yet to run for the callback and activation receipts.
`activation_state()` is a cached observation: `Pending`, `NoListenerReady`, or one
`Captured` receipt. A receipt names exactly one FULL screenshot requested after a
current General Applied ACK and delivered with completed host copy; it does not
certify Chromium committed the callback effects or presented them. Ordinary draws
have no receipt. The first exact NoListener uses one extra bounded screenshot/FULL
for static progress, then retries remain stable. Existing document/user readiness
is unchanged.

## Isolation and bounds

Project launches require `systemd-run --user --scope`, cgroup v2, and bubblewrap. Before
loading CEF or project content, the trusted bootstrap verifies actual kernel limits of
one view: aggregate memory1GiB (1.75GiB when the browser composites on the GPU), swap
zero, and128tasks. Each further view of the instance raises them by 768MiB (1.5GiB) and
64 tasks before the browser learns of it; after a view closes they drop back once usage
is under them. An instance holds at most five views. The scope stops on OOM. Bounded trials
have a manager lifetime backstop; continuous mode retains independent startup,
host/UI heartbeat and shutdown watchdogs. Missing enforcement fails closed. The browser sandbox
remains enabled; no sandbox-disabling or web-security-disabling flags are used.

Bubblewrap exposes read-only `/usr`, public font configuration, the selected trusted
CEF runtime, helper, and project root. It supplies private `/proc`, devices, a `/tmp`
sized for the scope's memory limit at five views (its pages count against that limit), and
a 16 MiB `/home`; the namespace root is read-only. No host home, display,
session sockets, or host network is mounted. The runtime directory is trusted and must
not contain personal files. A browser namespace is additional confinement, not a claim
that this old external Chromium runtime safely supports every hostile page.

Files of any size and number are served, 64 KiB at a time for as long as one turn of the
browser loop allows, under ASCII relative paths up to 1024 bytes/depth 16. Linux `openat2` beneath/no-symlink/no-magiclink resolution rejects
traversal and symlink escapes. The HTTP server allows eight connections, 8 KiB headers,
a three-second request deadline, and bounded writes per tick. CSP denies external
connections, workers, frames, foreign media, forms, and object embeds. The paint pool contains
three preallocated maximum-size buffers. Versioned IPC checks extent, seals, exact FD
count/CLOEXEC/size, publication, sequence and generation before allocation. Stderr retains
64KiB and permits1MiB per bounded session or per60second continuous window.

`with_lifetime(CefLifetime::Continuous)` runs until stopped. The default remains
`Bounded(20s)`; explicit bounded trials accept1second..1day. Legacy `with_timeout`
keeps1..30seconds. First authored paint has30seconds, and so has a silent browser
after it (one budget, `cef_activity::PAGE_BUDGET`); its exit is seen at once. Host commands renew an independent5second bootstrap lease.
Host EOF or an expired lease kills the sandbox at once. `stop` kills the whole scope and
waits for the kernel to tell that it is empty: the browser has nothing to save. Owned
scopes use--collect, including failed exits.

`CefRecovery::{recreate,stop}(&mut Option<CefInstance>)` transfers only after worker spawn.
`poll()` returns Pending/Ready(Box<CefInstance>)/Retryable/Failed/Stopped. Retryable preserves
the securely opened root across backoff. A new checked epoch begins only after old
native retirement; viewport and browser-PCM generations include that epoch. Protocol,
asset and known resource faults cannot recreate. `recovery_reason()` exposes classified
operational failures; missing resource evidence stays fatal. Failed retains its owner
and requires the application's fatal shutdown path. Normal loops poll retirement;
Drop is a blocking best-effort fallback, not cleanup evidence.

`CefInstance::launch` is a narrower embedded-first-party-fixture entry and does **not**
provide aggregate memory/PID caps. It must not be repurposed for external projects.

## Runtime and checks

The dynamic loader requires exact CEF158.0.7, Chromium158.0.8127.108, API13500 and
platform hash `5b7c2284ed2542cf6212981d62ca9122fb2a4e88`. A mismatch is rejected before
initialization. The CEF SDK is not a build dependency. Generated bindings, layout
assertions, and reproduction instructions live under `tools/cef135`.

```sh
tools/dev cargo test --locked -p wlr-web
WLR_CEF_RUNTIME=/path/to/matching/runtime tools/dev cargo test --locked -p wlr-web --test cef -- --ignored --test-threads=1
WLR_CEF_HELPER=/absolute/path/to/wlr-cef-helper WLR_CEF_RUNTIME=/path/to/matching/runtime tools/dev cargo test --locked -p wlr-web --lib cef_session::tests -- --ignored --test-threads=1
tools/dev cargo run --locked -p wlr-web --example cef_first_paint -- target/debug/wlr-cef-helper /path/to/matching/runtime artifacts/types-web/cef
tools/dev cargo run --locked -p wlr-web --example cef_project_probe -- target/debug/wlr-cef-helper /path/to/matching/runtime /path/to/project index.html UTC artifacts/types-web/project
```

The capped project example checks three distinct authored frames separated by at least
1.1 seconds, full BGRA-to-shared-wgpu readback equality, resize generation/extent, and
clean shutdown. The local black-clock project passed this route at 1280×720 with six
readable clock columns; its Steam assets are not included in this repository. Explicit
native tests cover ABI mismatch, namespace confinement, retained browser sandbox,
partial-pipe backpressure, root replacement, shutdown, and native-lifetime fail-stop.
Miri is unavailable on the pinned toolchain; real CEF FFI would also be outside its reach.

## Bounded web audio

`wallpaperRegisterAudioListener` is installed in the main renderer context before authored
scripts run. One function receives 128 values:64 left low-to-high then64 right low-to-high,
following the [official WE contract](https://docs.wallpaperengine.io/en/web/audio/visualizer.html).
Rare values above1 are preserved. Host FFT frequency boundaries and normalization are a
separate documented host policy; WE does not specify those details. This API does not
implement the general Wallpaper Engine property/input surface.

`set_spectrum_state` selects an independent monitor generation and Running/Paused state.
`submit_spectrum` accepts finite nonnegative values and the original capture `Instant`;
future timestamps are errors. Paused, old-generation, expired and rate-limited submissions
return false. Unavailable capture must invalidate state or stop submitting, never invent
a fresh zero sample. The250ms data lifetime uses a conservative cross-process monotonic
deadline, checked again immediately before calling JS. Updates are admitted at most once
per34ms; one current-context envelope is in flight and one pending snapshot is replaceable.
The separate30s ACK watchdog limits renderer liveness. Reload releases every old V8 reference;
old context data/ACKs cannot invoke the replacement listener or clear its ticket.

Pages play the sound and video files of their project in every configuration: the browser
asks for ranges, and the origin answers with up to 4 MiB of a file of any length.
`CefConfig::with_local_audio()` explicitly enables local-media/WebAudio capture, retaining
all filesystem/network/cgroup limits; without it the browser is muted.
Default capture and rendering configurations remain silent. CEF's Alloy audio handler
intercepts source playback; no browser audio device or host audio/session socket is exposed.
The host owns actual audible playback. Installed CEF158 decoded first-party MP3,
Ogg Vorbis and FLAC fixtures through its audio callback to public `poll_audio()`;
independent stereo frequency and contiguous sample-count checks passed. This decoder
checkpoint does not establish native sink/monitor playback or generic HTML media
compatibility. DRM and remote media remain unsupported.

The short native geometry checkpoint passed five exact resize cases at scale150:
requested DIP701×503,2304×1440,1440×2304,2304×1440,701×503. Physical paints,
source-derived integer DOM dimensions, DPR, outermost edges, CSS markers and current
generations matched, including2880×1800 eDP and1800×2880 portrait paints. These short
tests do not establish sustained throughput, GPU presentation or background playback.
The same checkpoint run also recorded earlier failures and a host-death harness failure.

CEF callback planes are copied into a preallocated stereo48kHz FIFO before return.
The callback's signed Unix-epoch PTS is not used as a playback clock: output timestamps
start at zero and advance by actual sample counts within each browser-stream generation.
`poll_audio()` returns finite normalized interleaved L/R chunks of at most480 frames.
Browser PCM, monitor and viewport generations are independent. Service active PCM at least
every8ms and drain the bounded available chunk budget independently of paint cadence.
The observed8KiB kernel pipe cannot sustain a34ms consumer cadence; the retained failed
common diagnostic establishes that transport constraint. No pipe/FIFO capacity is enlarged.
Wire packets contain at most480 stereo frames plus one64-byte header (<=3904 bytes),
written atomically with nonblocking Linux PIPE_BUF guarantees. WouldBlock/Interrupted retain
the exact lease/packet; unsent old-generation data is retired at an atomic boundary.
A dedicated PCM pipe lets
PCM progress while maximum-size paints are backpressured. The helper FIFO includes queued
and checked-out blocks and allows at most9600 frames/16 buffers; the host FIFO separately
allows9600 frames/64 packets. These are separate bounds, not a200ms end-to-end latency claim.
Discontinuous or malformed data ends the session. A side that falls behind by its whole FIFO
drops the old sound and goes on live, and the loss is never hidden: the helper starts a new
generation, the host lets the timestamp of the next chunk jump. The writer cannot hold the producer's bounded CPU-only mailbox lock during I/O.

Native checks cover stereo/bin pixels, one timestamp held450ms before/during V8 preparation,
missing ACK timeout, real page reload with old data/ACK replay, continuous authored WAV
L440/R1760Hz capture, MAX paint progress,800ms unread paint with contiguous PCM, live sound
after a stall and clean stop. The common AU04 proof uses the actual private sink monitor and
production FFT before the real renderer and shared wgpu uploader. A synthetic flat-spectrum
Hexagon saturation attempt is retained as a failed stress artifact; it is not a normal-use
or system-monitor acceptance result.

After building the helper, explicit audio checks are:

```sh
WLR_CEF_RUNTIME=/path/to/matching/runtime tools/dev cargo test --locked -p wlr-web --test cef_audio -- --ignored --nocapture --test-threads=1
WLR_CEF_HELPER=/absolute/path/to/wlr-cef-helper WLR_CEF_RUNTIME=/path/to/matching/runtime tools/dev cargo test --locked -p wlr-web --lib cef_session::tests -- --ignored --nocapture --test-threads=1
```

The development-only `cef_spectrum_probe` accepts `--monitor-sink SINK` after its five
normal positional arguments. It uses production `MonitorCapture`; it neither starts a
producer nor changes the default sink. After `MONITOR_READY`, the15s trial expects silence
for3s, moderate stereo tones for6s, then silence for6s. `--hexagon-observer` additionally
creates an explicitly labelled scratch diagnostic for the exact selected Hexagon JS hash.
The original author script stays byte-identical; only scratch HTML appends a first-party
read-only observer. Pixel ROIs show real author LF/HF state and actual normal-line shaking
used in coordinate calculation. They establish attributed authored geometry response;
untouched random-canvas screenshots alone do not. Original Steam assets are never modified
or committed. The five-argument mode remains explicitly synthetic.

The verified CEF library stays mapped until this dedicated helper process exits. The browser
process ends with `_exit`, without `cef_shutdown`: all it holds goes with the process and its
private file system. A closed view still gives back its callback roots only once CEF holds none.

## Dependencies

Dependencies reuse workspace image, serde_json, thiserror and rustix. The additional
base64 0.22.1 codec is MIT/Apache-2.0 and libloading 0.8.9 is ISC; dynamic loading avoids a
build-time CEF SDK/link requirement. CEF/Chromium core is BSD licensed with third-party
notices; runtime distribution and security updates remain deployment responsibilities.
No GPL/AGPL implementation code is copied.
