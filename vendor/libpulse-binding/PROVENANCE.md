# Local patches

This directory vendors the published `libpulse-binding` 2.30.1 crate. Its version,
normalized Cargo manifest, original Cargo manifest, published lockfile and existing
APIs remain unchanged. No system installation is modified.

The original package is licensed **MIT OR Apache-2.0**; complete `LICENSE-MIT` and
`LICENSE-APACHE` files are retained byte for byte. The local extension uses the
same license choice. The upstream source explains its PulseAudio-header
documentation provenance in `README.md` and source headers; that material is
preserved.

## Published baseline

- crates.io package: `libpulse-binding` 2.30.1.
- Published archive SHA-256:
  `909eb3049e16e373680fe65afe6e2a722ace06b671250cc4849557bc57d6a397`.
- Published `.cargo_vcs_info.json`: commit
  `309508b0a1de36271c6ebd8d3dbfa4b58ed3ac5e`, repository path `pulse-binding`.
- [Exact published repository baseline](https://github.com/jnqnfe/pulse-binding-rust/tree/309508b0a1de36271c6ebd8d3dbfa4b58ed3ac5e/pulse-binding).
- Research comparison commit
  `ee43edac89101bb8880ecbc5e295c0ad3a6941c8` identifies the separately inspected
  upstream tag/HEAD, **not** the published package baseline.

All 46 published files were compared against the cached archive and installed
Cargo extraction before patching. `upstream-checksums.json` records the archive
checksum and per-file SHA-256 values **before** this patch. Cargo's local
`.cargo-ok` extraction marker is excluded because it is not published package
content. The original package did not contain `.cargo-checksum.json`; the local
checksum manifest does not pretend to be one.

## Exact local changes

- `src/lib.rs`: a comment attributing the Font Awesome warning icon used in the crate
  documentation (CC BY 4.0); no code change.
- `src/stream.rs`: private module/re-export and
  `unsafe Stream::drain_owned_local(&mut self) -> Option<OwnedDrain<'_>>`.
- `src/stream/owned_drain.rs`: one owned, thread-confined callback/operation guard.
- `src/stream/owned_drain_tests.rs`: Rust-only ownership shims for that same guard
  core, callback and cleanup path.
- `src/context/introspect.rs` and `src/context/mod.rs`: module wiring and
  re-exports for `OwnedIntrospection` and `OwnedContextRequest`.
- `src/context/owned_introspection.rs`: owned local sink, source and server
  introspection. The other-audio monitor uses the shared operation owner through
  three additional `Context` methods (`subscribe_owned_local`,
  `get_sink_input_info_list_owned_local` and `get_sink_input_info_owned_local`).
- `src/context/owned_introspection_tests.rs`: Rust-only ownership shims and
  callback tests for the local context and introspection requests.
- `src/context/mod.rs` and `src/stream.rs` use `usize::MAX` for size sentinels.
  `src/format.rs` and `src/mainloop/standard.rs` use `i32::MAX` for C API bounds.
  These associated constants replace the deprecated `std::usize::MAX` and
  `std::i32::MAX`, including the corresponding documentation and comment references.
- This provenance document and `upstream-checksums.json`.

Generic `Operation`, its callback ownership logic and the upstream stream and
context methods retain their published behavior. The local entry points use
their own guards. Workspace Cargo patch/lock integration is a separate change
by the workspace dependency owner.

## Safety contract and native evidence

The new constructor is unsafe because Stream erases its mainloop type and is
Send/Sync in the original binding. The caller must use a thread-confined standard
mainloop, retain context/mainloop through guard destruction, and serialize native
access, callback dispatch, guard access/cancel/Drop on that same thread, including
unwinding. Creation and guard access/destruction occur outside callbacks. A
threaded mainloop is unsupported. The guard retains the actual mutable Stream
borrow, is neither Send nor Sync, and provides no raw native accessor.

The callback allocation is converted with Box::into_raw before native
registration and retained in a private non-cloneable raw RAII owner. While native
callbacks can access it, no Box or exclusive reference is recreated; owner moves
only move raw pointers. Null creation drops the raw allocation guard immediately.
After cancel/unref, its Drop reconstructs Box::from_raw exactly once. This avoids
assuming that a stable address alone preserves raw alias rights across Box moves.
The callback allocation contains a local Cell receipt. The callback only
records `success != 0`, invokes no user code, does not own/free userdata and cannot
unwind. Null native creation releases the allocation. Native operation Done does
not imply a successful callback. Pending cancellation suppresses future callback
delivery; cleanup cancels if running, unreferences the owned operation exactly
once, and only then frees callback storage. Cancel after completion preserves the
receipt and native Done state. None/false callback receipts never mean success.

The reviewed native source is PulseAudio v17.0:

- [Native nullable drain creation](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/stream.c#L1734-L1754).
- [Drain completion and callback-before-Done ordering](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/stream.c#L2284-L2304).
- [Terminal unlinking and clearing callback/userdata](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/operation.c#L79-L125).
- [Native cancellation contract](https://www.freedesktop.org/software/pulseaudio/doxygen/operation_8h.html).

### Owned context requests

The caller uses a standard nonthreaded mainloop and serializes registration,
dispatch, guard access, cancellation and destruction on its thread. Guard
access and teardown occur outside callbacks, including during unwinding.
Callbacks must not reenter dispatch or disconnect or destroy the context. The
mainloop outlives the native context. `OwnedContextRequest` is neither Send nor
Sync and exposes no native operation pointer.

The guard retains one native operation reference and uniquely owns the raw
`Box::into_raw` userdata allocation. On null registration, the allocation is
released immediately. The subscription proxy records the acknowledgement without
calling user code. The sink input proxy borrows the allocation and passes
borrowed items and End/Error through an unwind barrier that also covers item
conversion. Both proxies leave userdata ownership with the guard.

Native completion and cancellation unlink the operation and clear its callback
and userdata. Context failure, disconnection and destruction also unlink all
pending operations by cancelling them without invoking their reply callbacks.
The guard's own operation reference remains valid after context unlink.
On Drop, it cancels if the operation is still running, releases the native
reference and reconstructs the userdata Box exactly once. The monitor drops
guards outside dispatch as soon as it observes a terminal state or exits on
timeout, disconnect or shutdown. An explicit cancel followed by Drop uses
the same cleanup order.

- [Context unlink and destruction](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/context.c#L196-L237).
- [Unlink on context failure or termination](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/context.c#L287-L303).
- [Native operation references and terminal unlink](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/operation.c#L31-L130).
- [Sink input replies and terminal operation state](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/introspect.c#L1106-L1198).

## Validation boundary

For the drain patch, scoped rustfmt used edition 2021 on the two new files. The
existing stream file retains upstream formatting apart from the inserted hunk.
Cargo, native and Miri checks were unrun when the patch was prepared.

Seven pure-Rust controls cover null creation/free, true/false callback retention,
Done without callback, pending cancellation and callback suppression, repeated
cancel, cancel after completion and exact cancel → unref → state-free ordering.
The explicit raw-owner move control exercises callback access after
moving the owner through heap and queue storage. Three compile-fail rustdoc controls cover the live stream borrow, non-Send and
non-Sync. Shim tests do not establish actual PulseAudio tail playback or actual
native cancellation behavior. Miri can exercise the pure-Rust shims but not real
PulseAudio FFI. Real native tail validation requires a separately authorized run.

The owned context request shims exercise the production proxies for subscription
acknowledgement and sink input End/Error. The Rust-only backend counts callback
storage drops and checks their order after the last reply, cancellation before a
reply (including repeated cancellation), dropping a pending request and native
context unlink without a reply. These tests and live-server checks were unrun
when the patch was prepared.
