# Opt-in CEF API 13500 bindings reproduction

This developer tool reproduces the generated **API 13500, x86_64 Linux** Rust C API
bindings without downloading the CEF binary SDK or changing the normal Cargo build.
It loads an explicitly supplied trusted runtime only for version/hash queries; it
never initializes CEF, starts a browser, changes sandbox settings or changes desktop
configuration.

Run from the repository root with the existing Rust toolchain, Python >= 3.12
(`tarfile` data filter), Clang/libclang and Cargo already available:

```sh
tools/dev python3 crates/wlr-web/tools/cef135/prepare.py \
  --runtime /path/to/pinned/libcef.so
```

The default writable cache is `.local/web-cef` relative to the current working
directory. To keep a separate cache/output:

```sh
tools/dev python3 crates/wlr-web/tools/cef135/prepare.py \
  --runtime /path/to/pinned/libcef.so \
  --cache .local/web-cef-repro \
  --output .local/web-cef-repro/cef_api13500_linux.rs
```

Use `--offline` after the two source inputs and Cargo dependencies are cached.
`--cargo` and `--clang` can select existing executables; no packages are installed.
The official hash adapter requires a Clang executable path without whitespace.

The tracked bundle contains templates, not an active nested Cargo workspace.
`prepare.py` copies `Cargo.template.toml`, `Cargo.lock` and `generator.rs` into an
isolated generator beneath the ignored cache; smoke templates are handled likewise.
Both Cargo target directories are explicitly placed under that cache. Cargo uses
`--locked`; default invocation may fetch the small pinned codegen dependencies.
No runtime SDK auto-download/build script is used. Nothing runs during normal
workspace builds. The caller chooses when to copy the verified output into source.

## Pinned inputs

| Input | Exact source | Bytes | SHA256 |
| --- | --- | ---: | --- |
| CEF source tar | [CEF commit cbc1c5b766aec457ec3a565ea4c738bfc6066564](https://codeload.github.com/chromiumembedded/cef/tar.gz/cbc1c5b766aec457ec3a565ea4c738bfc6066564) | 2,493,083 | `f246cf83547f3acf4ad90c01dd5f522b430ce7b987e1aa3d750bdda276eea06f` |
| Chromium network error header | [135.0.7049.52 net/base/net_error_list.h](https://raw.githubusercontent.com/chromium/chromium/135.0.7049.52/net/base/net_error_list.h) | 38,724 | `4a0293e17f4668f73e8cccb24d59df67258e54a2c9a15a2000ad7019cbe37382` |

Downloads are read with an exact-size-plus-one cap and timeout, then verified before
use. Cached inputs are checked again. Extraction limits are 4,096 entries and 32 MiB
uncompressed; Python's data filter rejects unsafe archive paths. Invalid inputs
fail explicitly. The emitted `source-provenance.json` records these same pins.

CEF's official parser/CAPI generator creates 103 headers. Its official API versions,
config, version and path metadata generators are reused. The Chromium header replaces
the source-tree shim as CEF distribution packaging specifies. Config selects x64
and the official Linux default CEF_X11. The version template receives the pinned version constants of
that commit because the ordinary formatter needs a full Chromium checkout and CEF git
history; no C layouts are handwritten.

The bindings come from the sources of CEF 135 and describe API version 13500, which
later releases keep: the engine runs them on the runtime it pins (`COMMIT` and
`VERSION` in `src/cef/helper.rs`). `--runtime` takes that library, or any other that
provides this API version. The first CEF call in an owned 10-second query process is
`cef_api_hash(13500, 0)`. Required Linux hash: `5b7c2284ed2542cf6212981d62ca9122fb2a4e88`.
No CEF structs/callbacks are passed during this preflight.
Official `CefApiHasher` recomputes API hashes for Linux, Mac and Windows and compares
all three against the pinned JSON, using the selected existing Clang executable.

## Generated output and verification

Bindgen is pinned to **0.72.1**, default features disabled, runtime libclang enabled.
The full dependency lock is included. Earlier 0.71.1 produces incorrect forward
struct declarations with installed libclang 23; native layout assertions detected
that failure. The [0.72.1 release](https://github.com/rust-lang/rust-bindgen/releases/tag/v0.72.1)
contains the newer Clang compatibility fix. The validated machine used libclang
23.1.4 and the repository Rust toolchain; the tool does not install or update either.

Generator options: API 13500 passed to the preprocessor, explicit
`x86_64-unknown-linux-gnu` target, Rust 2024 output, wrapped unsafe operations,
required dynamic `CefApi` symbols and narrow callback class allowlists. Other CEF
classes use generated opaque representations. The full renderer/V8/audio/message and frame/load handlers plus
`cef_string_userfree_utf16_free` are included. Generated bindings use libloading
0.8.9 at runtime and require no link-time CEF library.

The reference output SHA256 is:

```text
f2cb7cf681ccb7b50c9cf0666531c64288e437fab785a606c378f303630ad85d
```

The portable bundle reproduced that exact checksum in a fresh ignored cache.
The tool fails if the generated checksum differs: inspect the toolchain/output and
review changes instead of silently updating the reference. Both generator and smoke
Cargo projects are development-only; no root workspace dependency is added.

`layout.c` validates native C layouts, and compiling the smoke checks every generated
Rust size/alignment/field-offset assertion. Explicit cross-checks include settings
440 bytes, window 88, app 80, client 192, render handler 176/on_paint 96, load handler
72/on_loading_state_change 40, frame 248/is_main 160/get_url 200. The smoke loads the
explicit runtime and resolves all generated required symbols, then checks the
API version and hash again without initialization. The smoke itself has a 10-second limit. Logs,
`generated-hash.json` and `result.json` stay in the cache.

This verifies source generation and the ABI boundary only. Browser initialization,
CEF sandbox operation, OnPaint streaming, lifecycle and desktop playback require
separate runtime checks. Miri does not execute these real native CEF calls.

CEF's full BSD-style notice is in `CEF-LICENSE.txt` and embedded in the generated
bindings. Keep it with copies of the bindings. The tool does not redistribute the
CEF runtime or downloaded SDK assets.

Audio-stage expansion adds full cef_audio_handler_t/audio_parameters, render process
handler, V8 context/value/handler/exception, CefValue/CefListValue/process message.
New globals: process_message_create, list_value_create, v8_context_get_current_context,
v8_value_create_function/array/double/undefined. These names use C API underscores.

The startup-readiness prototype additionally keeps the exact
`cef_dev_tools_message_observer_t` and `cef_registration_t` definitions rather
than opaque pointer-only placeholders. Generated layout assertions cover observer
size80/result callback offset48 and registration size40. No new global symbols
or runtime ABI version changes are required.
`cef_display_handler_t` is kept for the console messages of a page: size 128, console
callback offset 88.
C layout assertions also check audio parameters 24, audio handler 80/packet offset 56,
render process handler 112/context-created offset 72, V8 context 112/value 456/handler 48/
exception 104, list 264/value 216/process message 88. No constructor is called by smoke.
