#!/bin/bash
# Runs in the container of packaging/linux/build-packages.sh:
#   build.sh ARCHIVE RELEASE WITH_CEF [CEF_ARCHIVE]
# /src is the checkout, /out gets the packages. Without CEF_ARCHIVE the CEF archive is downloaded once
# and kept in /sources.
set -euo pipefail
umask 022

archive=$1 release=$2 with_cef=$3
here=/src/packaging/linux/packages
aur=/src/packaging/aur
cef_source=''   # where the CEF archive comes from; only its package names it
cef='' cef_version=''   # the package with the browser runtime, for wallarium-web
out=/out
# The same path every time: makepkg writes it into the package, and the container is new for each build.
work=/tmp/wallarium-packages
mkdir "$work"
trap 'rm -rf "$work"' EXIT
# shellcheck source=packaging/linux/packages/formats.sh
. "$here/formats.sh"

# --- wallarium: aur-bin-update checks the archive against its .sha256 and sets the version.
cp -R "$aur/wallarium-bin" "$work/wallarium-bin"
python3 /src/tools/package.py aur-bin-update --archive "$archive" --pkgdir "$work/wallarium-bin"
version=$(sed -n 's/^pkgver=//p' "$work/wallarium-bin/PKGBUILD")
mkdir "$work/src"
tar --zstd -xf "$archive" --no-same-owner -C "$work/src"
SOURCE_DATE_EPOCH=$(stat -c %Y "$work/src/wallarium-$version-x86_64-linux/release-info.json")
export SOURCE_DATE_EPOCH
bash "$here/stage.sh" "$work/wallarium-bin" "$work/src" "$work/stage" wallarium
install -Dm0755 "$here/running-services.sh" "$work/stage/usr/lib/wallarium/running-services"
make_deb wallarium "$work/stage" "$version"
make_rpm wallarium "$work/stage" "$version"
for hook in wallarium wallarium-remove; do
	install -Dm0644 "$here/$hook.hook" "$work/stage/usr/share/libalpm/hooks/$hook.hook"
done
make_pacman wallarium "$work/stage" "$version" "$work/wallarium-bin" <<'EOF'
provides=()
conflicts=(wallarium-bin wallarium-git)
replaces=(wallarium-bin)
optdepends=('wallarium-web: web wallpapers')
backup=(etc/xdg/autostart/wallarium.desktop)
EOF
wallarium_version=$version wallarium_epoch=$SOURCE_DATE_EPOCH

# --- wallarium-cef158: the official CEF archive named and pinned by its AUR recipe.
[ "$with_cef" = 1 ] || exit 0
recipe=$aur/wallarium-cef158-bin
# shellcheck source=/dev/null disable=SC2154,SC2034
{ read -r version; read -r source; read -r sum; } < <(. "$recipe/PKGBUILD"; printf '%s\n' "$pkgver" "${source[0]}" "${sha256sums[0]}")
name=${source%%::*} cef_source=${source#*::} cef_archive=${4:-/sources/${source%%::*}}
if [ $# -lt 4 ] && ! echo "$sum  $cef_archive" | sha256sum --status -c - 2>/dev/null; then
	echo "downloading $name"
	curl -sSfL --retry 3 --connect-timeout 30 --speed-time 60 --speed-limit 1000 -o "$cef_archive" "$cef_source"
fi
echo "$sum  $cef_archive" | sha256sum -c -
size=$(sed -n 's/^CEF_SIZE=//p' /src/packaging/linux/install.sh)
[ "$(stat -c %s "$cef_archive")" = "$size" ] || { echo "$cef_archive is not the $size bytes install.sh expects" >&2; exit 1; }
mkdir "$work/cef"
tar -xf "$cef_archive" --no-same-owner -C "$work/cef"
SOURCE_DATE_EPOCH=$(stat -c %Y "$work/cef/${name%.tar.bz2}/LICENSE.txt")
bash "$here/stage.sh" "$recipe" "$work/cef" "$work/cef-stage" wallarium-cef158
rm -rf "$work/cef"
# As makepkg does: upstream leaves 1 GiB of debug information in, and the engine refuses a runtime
# file above 512 MiB.
strip --strip-unneeded "$work"/cef-stage/usr/lib/wallarium/cef158/*.so
# The manager admits only the build with this ID.
id=$(readelf -n "$work/cef-stage/usr/lib/wallarium/cef158/libcef.so" | sed -n 's/^ *Build ID: //p')
expected=$(sed -n '/^const BUILD_ID/,/^];/p' /src/crates/wlr-app/src/manager_cef_runtime.rs |
	grep -o '0x[0-9a-f]\{2\}' | sed 's/^0x//' | tr -d '\n')
[ "$id" = "$expected" ] || { echo "libcef.so has build ID $id, manager_cef_runtime.rs expects $expected" >&2; exit 1; }
echo "libcef.so has the build ID the manager expects: $id"
cef=wallarium-cef158 cef_version=$version
make_deb "$cef" "$work/cef-stage" "$version"
make_rpm "$cef" "$work/cef-stage" "$version"
make_pacman "$cef" "$work/cef-stage" "$version" "$recipe" <<EOF
depends+=(bubblewrap)
conflicts=($cef-bin)
replaces=($cef-bin)
EOF

# --- wallarium-web: no files, only the pair of wallarium and the browser runtime it works with.
SOURCE_DATE_EPOCH=$wallarium_epoch
mkdir "$work/web"
make_deb wallarium-web "$work/web" "$wallarium_version"
make_rpm wallarium-web "$work/web" "$wallarium_version"
make_pacman wallarium-web "$work/web" "$wallarium_version" <<EOF
pkgdesc='Web wallpapers for Wallarium'
license=(GPL-3.0-or-later)
depends=(wallarium=$wallarium_version-$release '$cef>=$cef_version')
EOF
