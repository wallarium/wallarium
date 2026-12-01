# Original RGB/VFR video fixture

Generate the original synthetic FFV1 marker project (no external assets):

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/generate.py artifacts/video/original-vfr
```

The64×32 testsrc clip uses source PTS0,100,400,900ms (four frames),
100ms per-packet duration, FFV1/bgr0 in Matroska. RGB top-row markers independently
check channel ordering. `crates/wlr-video/tests/decode.rs` checks exact pixels,
VFR PTS, actual EOF, two loops, retained input FD, full-queue stop and color math.
The generated directory contains `project.json` and `clip.mkv`; keep generated
binaries out of source. The fixture does not prove corpus/hardware compatibility.

# Bounded video metadata inventory

VID-01A uses existing ffprobe CPU header inspection, never decoder workers, audio,
GPU, `show_frames`, requested full packet/frame scans or hardware decoding. ffprobe still performs
bounded internal codec/header analysis; this does not promise zero codec parsing. This is **not playback or
compatibility proof**. Current demuxer admission remains mov/matroska/webm/avi,
file/pipe only. Probe rejection means metadata UNKNOWN within that scope; it does
not prove that the media has no video or identify an unsupported codec. Raw facts
remain available when current SDR admission rejects color, aspect or side data.
Header rate mismatch is only a VFR candidate; equality does not prove CFR.
`alpha_mode` is a source tag, not proof of actual transparent pixels.

After a coordinated source freeze/build, run through the project's CPU runner:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/inventory.py \
  --inventory artifacts/local-corpus/cor01-final-20261115T113050Z/inventory.json \
  --inventory-sha256 c708824355ebc59d9395395b650be9110db84696d4e657d85488d0449b7a85bd \
  --probe target/debug/examples/metadata_inventory \
  --expected-video-count 43 --output artifacts/video/vid01a --timeout 600
```

The new output directory is private (0700); do not publish its media paths or
per-case raw facts. Its receipt retains all43 case IDs, per-case errors, rejected
admission and unknown outcomes. It validates unique IDs and exact denominator
against the hash-pinned COR input. No denominator shrinking or skip-as-PASS.
Each media file is opened with no-follow directory components, checked regular
and <=8GiB, hash-matched against COR, retained as helper stdin, then rehashed on
that same FD and checked against a fresh anchored path binding. Atime is excluded.
The global hash budget defaults to128GiB (counts both passes and executables);
exhaustion fails integrity explicitly. No full media prefix decode is performed.
Hashing reads bytes only and is bounded by the same600s overall deadline.

The Rust probe uses PrepareCancel's5s deadline,64KiB stdout/stderr limits and500ms
child retirement. The launcher caps helper stdout/stderr at256KiB each, waits at
most7s per child within the overall deadline, pins and retires its direct child with pidfd, waits500ms, then reuses the
project runner's subreaper/pidfd cleanup for adopted descendants (bounded2s).
No numeric process-group signals are used. This is an isolated sequential
launcher, not a general-purpose host cleanup utility: any pre-existing child
causes refusal before spawn/cleanup, and remains owned by its original caller.
The imported `tools/work_run.py` path and SHA256 are explicit receipt provenance. Any helper supervision/retirement
failure or Rust cleanup error latches a terminal fault: remaining cases are
NOT_RUN with unknown admission, the receipt is incomplete and exit is nonzero.
Ordinary typed probe errors with confirmed retirement can continue.
SIGTERM/SIGINT cancel work; remaining cases are still emitted as errors. A hard
SIGKILL cannot produce a successful receipt. Exit0 means completed integrity
inspection, including typed probe/admission rejections; it never means rendering.
Tool versions/hashes are recorded; source/build provenance comes from the runner's
coordinated freeze receipt. `ffprobe -max_alloc` is not a process RSS limit.

Pure launcher tests (only in the coordinated CPU slot):
`python3 tools/work_run.py cpu -- python3 -m unittest discover -s fixtures/video -p 'test_*.py'`.
Existing process cancellation/deadline tests and additional stdout/stderr cap tests
exercise the same production capture helper. Rust metadata behavior tests use
synthetic JSON, not external assets. No tests/probes should bypass root CPU slots.


# VID-01B B1: actual bounded CPU prefix

After an agreed source freeze and immutable example build, use the CPU slot:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/decode_inventory.py \
  --inventory artifacts/local-corpus/cor02-fresh-20261115T121430Z/inventory.json \
  --inventory-sha256 39cab990e831e45ad397debfe313fa1e3414d33bb621b47c148ab79590f9c336 \
  --decoder target/debug/examples/decode_inventory --expected-video-count 43 \
  --frames 16 --case-timeout 10 --timeout 600 --output artifacts/video/vid01b-prefix
```

The decoder example's direct interface is `OUTPUT_DIR FRAMES TIMEOUT_MS BYTE_CAP`
with securely opened media as stdin. The launcher reuses VID-01A's retained-FD,
COR identity/hash binding, cancellation, exact43case selection and owned-process
supervision. It does not decode audio or use GPU/CEF/Wayland/hardware decoding.

Each case has at most10seconds total including media hashes, the independent
packet prefix and decoder/stop/artifact checks, within one600second global budget.
The decoder receives the remaining budget minus1.1seconds reserved for explicit
stop/join; its public preparation still has the existing5second bound. Forced
outer cleanup is a failure, never evidence of successful decoder stop. The
example calls public `VideoDecoder::stop` and checks children of **all** its
threads before returning. The supervisor separately requires no remaining
adopted descendants before cleanup. If it must kill/reap any owner, the run is
terminal/incomplete even when that cleanup succeeds. No numeric group kills.

Read-ahead raw-frame storage is bounded by64MiB queue +32MiB worker-held frame
+32MiB partial frame +32MiB consumer frame (<=160MiB). Metadata, the example,
Python, native decoder internal buffers and libraries are additional. Sampled
helper/FFmpeg-tree VmRSS (including live adopted descendants of exited
intermediate parents) has a2GiB guard with observed sample count/maximum gap
and peak RSS in each case receipt. This sums shared pages conservatively; it is
not a hard kernel quota and cannot observe peaks between samples. `max_alloc`
is not an RSS cap. The supervisor polls at most10ms between pipe events, plus
actual sampling/scheduling work; measured sample gaps are retained, not assumed.

At most16 consumer output frames form the finite artifact prefix. Existing
bounded read-ahead, worker-held/partial buffers and codec analysis can decode
more frames internally;16 is not a native decode-work count.
Each delivered frame is written create-new as one RGBA file (<=32MiB/frame,
<=16frames/512MiB percase), then Python independently checks full opaque alpha,
shape/file size and SHA256 without retaining all pixels in memory. Artifacts
are private0700 case directories. Global output is capped at8GiB; partial failed
files still consume that budget. Global hash reads default128GiB. The receipt
retains raw signed source PTS, normalized PTS, actual durations and explicit SDR
color assumptions from the actual opened decoder. Prefix success proves neither
full original loop/EOF nor rendering/color correctness. Only an actually
observed EOF is labeled as such; no container/header duration clock inference.

A separate retained-FD ffprobe reads **at most64encoded video packets** and the
stream rational timebase, under the same whitelist,5second/64KiB/RSS bounds.
It requests no second decoder or full scan (bounded ffprobe analysis may still
decode internally). Sorted packet PTS are compared to the actual decoded prefix.
One video packet per output frame is an explicit scoped correspondence assumption,
not a general codec theorem; missing/discarded/duplicate data remains UNKNOWN or
failure. Signed source conversion truncates toward zero, normalized conversion
subtracts ticks before integer floor, and duration uses packet ticks only.
Duration mismatches remain mismatches; no fitted alternate field or tolerance.
The Rust helper's cross-check allows only the mathematically possible1ns
difference from subtracting separately truncated signed source timestamps.

The receipt records immutable decoder/tool versions and before/after hashes,
import-time helper hashes plus final unchanged checks, exact denominator, resource
witnesses and fatal retirement provenance. Full corpus independent color/geometry,
long-clip EOF/loop, VFR breadth and hardware decode remain later packets.

# VID-01B B2: two actual original-file cycles

Use the same immutable `decode_inventory` example with the fixed shortlist wrapper:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/cycle_inventory.py \
  --inventory artifacts/local-corpus/cor02-fresh-20261115T121430Z/inventory.json \
  --inventory-sha256 39cab990e831e45ad397debfe313fa1e3414d33bb621b47c148ab79590f9c336 \
  --decoder target/debug/examples/decode_inventory --expected-video-count 43 \
  --frames 2048 --case-timeout 60 --timeout 600 --output artifacts/video/vid01b-cycles
```

This validates the full43-video COR denominator, then selects exactly these five
predeclared case IDs (missing or duplicate cases fail):

- `7841bc8f88eb536cdb41b363`
- `3554c01b9aac2e827d302c15`
- `165332d24bb5d7e266862c98`
- `b4a897a3dc8e5ef13b374436`
- `5389074f549b0c999233fbb7`

`--include-4k` explicitly adds `5a58e505fb4e80246e09c46e`, changing the selected
denominator to six; no other case is substituted. Original files are neither
trimmed nor reencoded. Source bytes/retained FD/path binding remain COR-verified.
Header duration is only shortlist advice and never the actual loop-clock oracle.

The Rust example's optional final argument `cycles` selects a single public
VideoDecoder owner: open_cancellable, actual EOF, actual cycle_duration, restart,
second actual EOF, explicit stop. It has at most2048 delivered frames per cycle,
two cycles and60seconds total case time. Each delivered frame's actual signed
source PTS, normalized PTS, duration, extent, stride, byte count and opaque check
is streamed to a JSONL file. Each line is <=1024bytes; each file <=2048lines/2MiB.
The launcher independently enforces byte/line/count limits before JSON parsing,
checks monotonic timing and final actual-end arithmetic, and compares both loops'
whole PTS/duration/shape/count sequences and actual EOF-derived cycle lengths.

Only the first16 raw frames per loop are saved and independently SHA/alpha/shape
checked (<=1GiB raw +4MiB facts per case, still <=8GiB global charged artifacts).
Pixel byte equality between loops is claimed **only for those saved prefixes**.
No claim covers every remaining frame's byte equality or long files outside the
shortlist. The existing bounded64-packet independent integer prefix oracle is
applied to both saved prefixes; the complete tail comparison is between actual
loop observations, not a separate full-stream reference decode.

Raw-buffer/RSS/owned-child rules remain B1's. Child census must be empty at actual
EOF before restart, and after explicit final stop, before any supervisor cleanup.
The original synthetic FFV1 VFR fixture remains the exact known-RGB/all-frames
PTS/EOF/two-loop/backpressure reference. Corpus prefix header hints remain hints:
this shortlist does not turn unobserved VFR/CFR behavior into a capability claim.

# VID-01B B3: independent numeric color and bounded geometry

B3 adds SAR normalization before canonical orthogonal display rotation. Source
height (not transformed height) continues to select missing SDR color defaults.
SAR terms are positive bounded integers <=65535; nearest square-pixel width is
computed with checked integer arithmetic, half upwards. Original and output
extents retain8192-axis/8,388,608-pixel bounds. SAR absent/null/unknown/0:1 is
identity; malformed types/ratios fail. Resizing uses bicubic RGB sampling;
orthogonal rotations use exact pixel permutations. Zero rotation/SAR1 keeps the
original filter path. Geometry fixtures verify literal corners and exact output
shape, including SAR3:2 on SD640×576 rotated90° →576×960 (output looks HD but must
still use SD defaults). A2:3 nearest-width unit control exercises rounding.

Display matrices must be exactly one canonical orthogonal affine transform;
perspective, translation, shear, reflection, duplicate matrices, unknown side data
and contradictory matrix/rotation tags remain explicit rejections. Positive angle
uses the counterclockwise convention documented by libavutil/display.h. No other
HDR/interlaced/alpha capability is silently admitted. This is a bounded geometry
implementation, not arbitrary video transform support or GPU presentation proof.

`color_contract.py` is the predeclared independent formula/locked-value oracle
from the taskcard, with source matrix/range, inverse709/170M OETF, SMPTE-C→709
linear-primary matrix and sRGB encoding. It never calls a candidate FFmpeg filter.
Pure controls lock numeric values and wrong matrix/range/transfer/primaries
separations >=8 LSB. Every interior pixel/channel is checked against the fixed
<=3 LSB bound; alpha255 and extent/stride are strict. No tolerance fitting.

After a root-approved build/freeze, run in the coordinated CPU slot:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/color_inventory.py \
  --decoder target/debug/examples/decode_inventory --timeout 300 --output artifacts/video/vid01b-color
```

The fixed22 original cases retain literal-plane hashes, bounded lossless storage
checks, actual probe format/tags/SAR/displaymatrix facts, every actually missing
color field and the corresponding decoder assumption. Untagged RGB must genuinely
omit transfer and primaries; default YUV must genuinely omit matrix/transfer/
primaries. A separate bounded FFmpeg codec pass verifies only encoded literal
plane storage/repacking, never the independent RGB color-conversion oracle.
Literal RGB24 is stored losslessly as FFV1/bgr0 (channel packing only); source
verification extracts RGB24 again so undefined padding bytes are not an oracle.
RGB/YUV444 constant patch interiors exclude chroma interpolation. Tagged
matrix/range and SD576/HD578 default twins are not substituted for missing-field
coverage. In particular, if lossless storage cannot preserve yuvj444p **and**
missing range, that candidate stays NOT_VERIFIED with concrete fixture evidence;
codec-inferred/tagged pc does not count as a missing-range-default proof. The
receipt stays incomplete/nonzero while any required case is unverified or fails.
Required geometry failures are never converted to Unsupported PASS.

Generation, storage checks and actual candidate prefix use the existing bounded
owned-process/subreaper/RSS supervisor; no audio/GPU/desktop/hardware decode. The
whole run has a300s default/600s maximum deadline, fixed22-case denominator,1GiB
candidate-output and8GiB hash-read budgets; native/RSS limitations remain B1's.

Because production opening/query/geometry changed, rerun all43 CPU prefixes on
the same hash-bound COR inputs, then compare against the accepted stored B1
receipt without rescanning old raw files:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/compare_prefixes.py \
  --before OLD_VERIFIED_PREFIX_RECEIPT --after NEW_VERIFIED_PREFIX_RECEIPT \
  --output artifacts/video/vid01b-identity-regression.json
```

The comparison checks source identity, all stored prefix PTS/durations/extents/
stride/bytes, color assumptions and RGBA SHA256. New source integrity is proven
by the fresh prefix run. If an independent numeric test demonstrates an actual old
color bug, preserve the failure and document the justified semantic delta; do
not silently replace the baseline or keep the bug for hash equality.

### B2 4K diagnostic profile (separate proof, original FAIL retained)

`cycle_profile.py` validates the pinned complete 43-case COR inventory, then selects
ONLY `5a58e505fb4e80246e09c46e`. It retains the original B2 denominator six in
`diagnostic_scope`; selected diagnostic denominator one is not a replacement B2
result. Defaults and mandatory case bounds stay 60 seconds, 2048 frames per cycle,
two cycles. A timeout remains failed, with partial per-loop profile and last frame.
Run only in the coordinated CPU slot, with a fresh output directory:

```sh
/usr/bin/python3 tools/work_run.py cpu -- /usr/bin/python3 fixtures/video/cycle_profile.py --inventory PRIVATE_COR02 --inventory-sha256 PINNED_COR02_SHA256 --decoder IMMUTABLE_HELPER --expected-video-count 43 --timeout 600 --output FRESH_PRIVATE_OUTPUT
```

The wrapper enables `WLR_VIDEO_CYCLE_PROFILE=1`. The helper reports wall-time sums,
call counts and coarse Linux CPU ticks for open/restart/stop, successful versus
other polls, Pending sleeps, shape/timing, full alpha scan, raw prefix writes and
fsync, JSON serialization/writes/fsync. First/16th/last-frame offsets share the
helper start epoch. Counters are fixed-size per loop; partial timeout data remains
in the failed payload. `/proc/thread-self/stat` reads add observer overhead; CPU
samples use USER_HZ ticks rather than nanosecond CPU precision. The ending CPU
read is excluded from span wall time; the starting read is included.

The existing supervisor additionally samples at >=100ms cadence, at most 16
PID+starttime identities, preserving observed executable paths and first/last
CPU and I/O counters. Missing/racing samples are UNKNOWN; owner overflow explicitly
marks incomplete telemetry. These sampled deltas exclude lifetime edges, and
`rchar/wchar` include pipes whereas `read_bytes/write_bytes` describe storage I/O.
This is not a kernel profiler. Successful consumer poll time covers dequeue/tracking of a completed frame.
Pending includes worker/FFmpeg/transport/queue readiness. Pipe reads, metadata
validation and next-frame allocation/zeroing run in the separate decode worker,
so these costs appear in process-wide sampled helper CPU, not caller-thread ticks.
Child CPU still combines codec/color/rawvideo/framecrc. Teardown has a separate
profile key and is not a third cycle. Exact allocation and framecrc component attribution
remains UNRESOLVED. No optimization or increased timeout is implied.
