#!/bin/sh
# Build the Linux release archive of this checkout:
#   packaging/linux/build-archive.sh [release-archive options, e.g. --out-dir DIR]
# Needs podman, python3, zstd and strip on the host. The binaries are compiled in the pinned
# container of packaging/linux/build, so they need nothing newer than its glibc and name no path
# of this machine; strip and zstd of the host pack them. The archive goes to dist-out/ unless
# --out-dir says otherwise.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
rust=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$root/rust-toolchain.toml")
image=localhost/wallarium-release-build:$rust
target=$root/target/portable

podman build --build-arg "RUST=$rust" -t "$image" "$root/packaging/linux/build"
mkdir -p "$target"
# The crates cache is a named volume; the checkout is read-only. --init: cargo as PID 1 would ignore
# SIGTERM, and the build would outlive a stopped script.
podman run --rm --init --security-opt label=disable \
	-v "$root:/src:ro" -v "$target:/target" -v wallarium-release-crates:/opt/cargo/registry \
	-w /src -e CARGO_TARGET_DIR=/target -e "CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-$(nproc)}" \
	"$image" sh -c "cargo build --release --locked --workspace --bins && tools/crate_licenses.py /target/release/licenses"
exec python3 "$root/tools/package.py" release-archive \
	--target-dir "$target/release" --out-dir "$root/dist-out" "$@"
