#!/bin/sh
# Portability gate: the OS-independent crates must type-check for
# Windows and macOS. `cargo check` only — no linking, no target SDK. C sources of
# dependencies (QuickJS in rquickjs-sys) are compiled by `zig cc` for the target.
# Needs: `rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin`, `zig` in PATH.
# wlr-gui is checked with its binaries too (wallarium-picker, wallarium-tray): what
# is Linux-only there sits behind cfg with an Unsupported answer (decision `platform/wlr-gui-cross-check`).
# wlr-video is also checked with --tests (decision `platform/video-tests-cross-check`):
# tests that need Linux or Unix sit behind cfg. wlr-host-env too (decision
# `platform/host-memory-readings`): its non-Linux test of the memory readings
# runs only there.
# wlr-app (wallarium binary and tests) is checked for macOS only: it is Unix through
# and through (fds, AF_UNIX, rlimits), Windows needs the stage-2 manager split.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
crates="-p wlr-content -p wlr-cpu -p wlr-render -p wlr-script -p wlr-script-protocol -p wlr-control -p wlr-config -p wlr-shader-worker -p wlr-host-env -p wlr-audio -p wlr-platform -p wlr-video -p wlr-web"
export ZIG_GLOBAL_CACHE_DIR="${ZIG_GLOBAL_CACHE_DIR:-${CARGO_TARGET_DIR:-$here/../../target}/zig-cache}"
# Warnings fail the gate, like clippy -D warnings. RUSTFLAGS replaces
# .cargo/config.toml rustflags, so frame pointers are repeated here.
export RUSTFLAGS="${RUSTFLAGS:--C force-frame-pointers=yes} -D warnings"
status=0
for pair in x86_64-pc-windows-gnu:x86_64-windows-gnu aarch64-apple-darwin:aarch64-macos; do
    rust=${pair%%:*}
    zig=${pair#*:}
    var=$(printf %s "$rust" | tr - _)
    echo "== cargo check --target $rust"
    env "CC_$var=$here/zig-cc-$zig" "AR_$var=$here/zig-ar" \
        cargo check -j "${JOBS:-4}" --target "$rust" $crates --lib "$@" || status=1
    echo "== cargo check --target $rust -p wlr-video -p wlr-host-env --tests"
    env "CC_$var=$here/zig-cc-$zig" "AR_$var=$here/zig-ar" \
        cargo check -j "${JOBS:-4}" --target "$rust" -p wlr-video -p wlr-host-env --tests "$@" || status=1
    echo "== cargo check --target $rust -p wlr-gui --lib --bins"
    env "CC_$var=$here/zig-cc-$zig" "AR_$var=$here/zig-ar" \
        cargo check -j "${JOBS:-4}" --target "$rust" -p wlr-gui --lib --bins "$@" || status=1
    if [ "$rust" = aarch64-apple-darwin ]; then
        echo "== cargo check --target $rust -p wlr-app --bins"
        env "CC_$var=$here/zig-cc-$zig" "AR_$var=$here/zig-ar" \
            cargo check -j "${JOBS:-4}" --target "$rust" -p wlr-app --bins "$@" || status=1
        echo "== cargo check --target $rust -p wlr-app --tests"
        env "CC_$var=$here/zig-cc-$zig" "AR_$var=$here/zig-ar" \
            cargo check -j "${JOBS:-4}" --target "$rust" -p wlr-app --tests "$@" || status=1
    fi
done
exit $status
