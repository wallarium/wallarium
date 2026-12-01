# Isolated authored shader spike

This standalone Cargo workspace is a diagnostic tool, not engine integration or
scene/rendering support. It has no connection to current wallpapers. Only the
assigned operator runs builds, tests, compiler requests or GPU work.

The default build has no shaderc or GPU dependency. Branch A uses Naga 30.0.2;
`--features shaderc-backend` enables branch B, with shaderc 0.10.1 forced to build
its bundled native compiler from source. Build cost is separate from request
budgets. `--features gpu` exposes the explicit `gpu` command and backend probe API.
The lockfile is standalone; production Cargo files are independent.

## Operator commands

Always use the coordinated outer runner and a target directory **outside this
source directory**. These are command payloads, not permission to run them:

```sh
tools/dev cargo check --lib --bins --tests --locked --manifest-path tools/scene_shader_spike/Cargo.toml --target-dir /operator/chosen/target
tools/dev cargo test --locked --manifest-path tools/scene_shader_spike/Cargo.toml --target-dir /operator/chosen/target
tools/dev cargo build --locked --manifest-path tools/scene_shader_spike/Cargo.toml --target-dir /operator/chosen/target
```

Build B separately by adding `--features shaderc-backend`; do not claim A-only
build cost/RSS from a binary linked with shaderc. Pin the binary SHA and immutable
copy before requesting work. No extra native/GPU execution is implied by CPU GO.

```sh
/path/to/immutable-binary synthetic /new/private/output a
/path/to/immutable-binary corpus /private/baseline.json /private/six-effects-bindings.json /new/private/output both
/path/to/immutable-binary freeze /private/fixture-profile.json /new/private/frozen-output
/path/to/immutable-gpu-binary gpu /private/frozen-output/fixtures.json EXACT_SHA256 /new/private/gpu-output
```

Output directories must not exist. They are created mode0700; files are mode0600.
The corpus mode admits the six pinned metadata cases at explicit object0/effect0,
checking exact JSON, raw source SHA/origin, sparse textures and authored values.
It is not an arbitrary scene selector. `a`, `b`, `both` are the route arguments.
Disabled B returns an explicit error, without fallback. Compile-only outcomes
retain rendering NOT_RUN.

## Input, bindings and limits

Project loose files override PKG, then shared assets. Opened directory FDs and
openat2 BENEATH/NO_SYMLINKS/NO_MAGICLINKS enforce the namespace. PKG parsing retains
checked arithmetic, duplicate/traversal/range/count/asset/package bounds. Resolved
source closure bytes/origin/SHA are checked before and after each case.

Initial unmeasured profile: include depth16, closure64 files including JSON and
PKG, expanded stage1MiB, eight sampler slots,128 declarations,64 interface-array
indices,128 constants/64 combos, private IPC8MiB, compiler10s per request and60s per
job. RLIMIT_AS512MiB is an address-space limit, **not an RSS quota**. The parent
samples RSS every5ms; a normal worker reports VmHWM. RSS sampling can miss peaks.
RLIMIT_CPU/FSIZE/CORE/NOFILE and no_new_privs are also applied before request parse.
A separate500ms retirement deadline follows signalling; cleanup uncertainty is a
failure and stops further requests. Drop never blocks. Only the direct worker's
reap is proved; group signalling does not prove grandchild reap. Trusted compiler
code is not intended to spawn subprocesses. Outer runner cleanup is separate.

Both branches receive one normalized GLSL450 input and resource plan. pp-rs0.2.1
handles preprocessing inside the bounded worker; branch A never uses shaderc's
preprocessor. Metadata `material` identifiers match exactly. There is no legacy
alias table or filename/hash algorithm registry. Explicit combos override material
combos, then source-discovered defaults. Conflicting linked defaults are an explicit
first-profile refusal. Shader defaults remain distinct from authored overrides.

Only declarations active after combos enter the plan. Vertex and fragment use
separate std140 blocks at bindings0/1, preserving clouds' vec2/vec4 conditional
witness. Texture/sampler bindings are2+2*slot and3+2*slot in group0; sparse slots
retain their indices. Constant-index varying arrays are flattened to individual
locations. Dynamic interface-array indexing, matrix interfaces, literal `[1]`,
unsupported qualifiers/requirements and ambiguous metadata are explicit refusals.
Source include expansion precedes conditional preprocessing: unavailable or cyclic
inactive includes can be refused by this first profile. Commented includes and
metadata are ignored lexically. Built-in uniforms have no fabricated zero/default
values; GPU preparation requires explicit values.

Compile includes validation and WGSL round-trip validation. No unchecked SPIR-V
is sent to a driver. Compiler reflection checks explicit stage bindings/layouts.
Clip coordinates are unmodified, and SPIR-V coordinate adjustment is disabled to
match A. Top-left UV/identity MVP is an explicit test fixture policy, not an
upstream runtime projection claim.

## CPU fixture freeze

`freeze` consumes a JSON `FreezeConfig` (the concrete serde types are in main.rs).
Each case explicitly names a compiled response and SHA, dimensions17x13 or31x19,
source pattern, mask pattern7x5, attribute mappings, oracle role/parameters,
parameter-to-uniform mappings and uploaded values. `Authored` intent forbids
changing a resolved source value; `Diagnostic` permits explicit test changes.
The manifest records original and uploaded values per stage. Exact CPU oracle
parameters are checked against the independently supplied upload mapping;
edge kernel step must agree with DetectionSize/resolution and MVP must be identity.
Texture0Resolution physical and logical dimensions equal the source/output extent
in this profile. Water Texture1Resolution.xy must equal the uploaded mask's7x5;
its logical zw may differ explicitly to exercise the authored mask UV scale.
The water base direction remains an independently declared vertex policy to review
against the actual source closure. No shader label selects an oracle automatically.

The manifest contains original synthetic RGBA input bytes, vertices, sampler
profiles/LOD0/one mip, raw and quantized composite expected bytes, binding data,
program provenance and fixed QA tolerances. Declared mutation pairs require at
least8LSB RGB separation before GPU measurement. Freeze does not assert the full
QA coverage matrix is present; independent review must admit that matrix before
GPU GO. CPU expected bytes come from independent formulas, not generated GLSL/WGSL
or A/B output. Pixel/GPU results remain NOT_RUN until separately authorized.

`texture_assignment` defaults to `Original`. `SwapSourceMask` is an explicit water
diagnostic: actual7x5 mask bytes become slot0 and actual source bytes become slot1,
with original output extent, sampler slots, uniforms and vertex geometry retained.
Its independent CPU expected pixels use those swapped images. A declared mutation
pair must separate both CPU and measured GPU raw RGB by at least8LSB.

The `gpu` command admits only pinned A responses and frozen typed fixtures. Before
driver access it checks image/vertex/LOD/slot bounds, exact source closure and
uniform audit-to-upload packing, then the backend's validated WGSL capability
profile. Raw and composite RGBA captures, adapter identity and per-case failures
are retained separately. Response and fixture hashes are checked again after use.
This command does not compile shaders or apply the compiler worker's512MiB address
limit. It requires a separately admitted outer driver watchdog and RSS profile;
its90s checks between cases do not bound a blocked driver call.

## Dependency provenance

All exact versions/checksums are in Cargo.lock. Existing engine dependencies are
reused where practical. Naga30.0.2 is MIT/Apache-2.0, declared MSRV1.87; regex1.13.1
is MIT/Apache-2.0, MSRV1.65 (published crate manifests). pp-rs0.2.1 is BSD-3-Clause,
Naga's existing GLSL preprocessor dependency; using it directly gives both routes
one preprocessed semantic input. sha2 0.10.9 provides source/IPC provenance hashes.
Serde/serde_json provide bounded JSON IPC; rustix supplies safe Linux boundaries;
signal-hook preserves cancellation. wgpu/pollster are optional for later GPU work.

shaderc0.10.1 is Apache-2.0 ([published manifest](https://docs.rs/crate/shaderc/0.10.1/source/Cargo.toml)).
Its native source/license closure, support/MSRV on the pinned toolchain and actual
build cost need operator evidence; the feature deliberately does not claim a
preinstalled system library route. Transitive licence/advisory/MSRV acceptance is
not established by this spike. No other engine's GPL/AGPL implementation is copied.
