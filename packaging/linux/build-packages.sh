#!/bin/sh
# Build the deb, rpm and pacman packages from a finished release archive; nothing is compiled:
#   packaging/linux/build-packages.sh --archive dist-out/wallarium-<version>-x86_64-linux.tar.zst
# Needs podman. The archive's .sha256 file must lie next to it. The files and their .sha256 go to
# the directory of the archive unless --out-dir says otherwise.
#   --out-dir DIR      where the packages go
#   --release N        package release number (default 1): a new packaging of the same version
#   --no-cef           do not build wallarium-cef158, the browser runtime of Web wallpapers, and
#                      wallarium-web, which brings it
#   --cef-archive FILE use a downloaded CEF archive (its SHA-256 is still checked)
set -eu

die() { printf 'build-packages.sh: %s\n' "$*" >&2; exit 1; }
file() { [ -f "$1" ] || die "no such file: $1"; (CDPATH='' cd -- "$(dirname -- "$1")" && printf '%s/%s' "$(pwd -P)" "$(basename -- "$1")"); }

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
archive='' out='' release=1 cef=1 cef_archive=''
while [ $# -gt 0 ]; do
	case $1 in
	--archive) archive=$(file "${2:?}"); shift ;;
	--out-dir) mkdir -p "${2:?}"; out=$(CDPATH='' cd -- "$2" && pwd -P); shift ;;
	--release) release=${2:?}; shift ;;
	--no-cef) cef=0 ;;
	--cef-archive) cef_archive=$(file "${2:?}"); shift ;;
	*) die "unknown option: $1" ;;
	esac
	shift
done
[ -n "$archive" ] || die "--archive is required"
case $release in '' | 0* | *[!0-9]*) die "--release needs a positive number" ;; esac
in=$(dirname "$archive")
sources=$root/target/packages
mkdir -p "$sources"

# The base image and the package snapshot are those of the binaries.
base=$(sed -n 's/^FROM //p' "$root/packaging/linux/build/Containerfile")
snapshot=$(sed -n 's/^ARG SNAPSHOT=//p' "$root/packaging/linux/build/Containerfile")
image=localhost/wallarium-packages:$snapshot
podman build --build-arg "BASE=$base" --build-arg "SNAPSHOT=$snapshot" -t "$image" "$root/packaging/linux/packages"
# --init: a stopped script stops the container.
set -- "$image" bash /src/packaging/linux/packages/build.sh "/in/$(basename "$archive")" "$release" "$cef"
[ -z "$cef_archive" ] || set -- -v "$cef_archive:/cef.tar.bz2:ro" "$@" /cef.tar.bz2
exec podman run --rm --init --security-opt label=disable \
	-v "$root:/src:ro" -v "$in:/in:ro" -v "${out:-$in}:/out" -v "$sources:/sources" "$@"
