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
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# NAME STAGE VERSION: the staged tree as a deb.
make_deb() {
	local name=$1 tree=$work/deb/$1 version=$3-$release
	local file=/out/${name}_${version}_amd64.deb doc=$work/deb/$1/usr/share/doc/$1
	mkdir -p "$work/deb"
	cp -a "$2" "$tree"
	# Debian keeps licence texts in the doc directory; GPL-3 itself is in common-licenses.
	mkdir -p "$tree/usr/share/doc"
	mv "$tree/usr/share/licenses/$name" "$doc"
	rmdir "$tree/usr/share/licenses"
	if [ "$name" = wallarium ]; then
		rm "$doc/LICENSE"
		cp "$here/$name.copyright" "$doc/copyright"
	else
		sed "s|@SOURCE@|$cef_source|" "$here/$name.copyright" > "$doc/copyright"
		cat "$doc/LICENSE.txt" >> "$doc/copyright"
		rm "$doc/LICENSE.txt"
	fi
	printf '%s (%s) stable; urgency=medium\n\n  * Release %s.\n\n -- %s  %s\n' "$name" "$version" "$3" \
		"$(sed -n 's/^Maintainer: //p' "$here/$name.control")" "$(date -R -u -d "@$SOURCE_DATE_EPOCH")" |
		gzip -9n > "$doc/changelog.Debian.gz"
	if [ -f "$here/$name.lintian-overrides" ]; then
		install -Dm0644 "$here/$name.lintian-overrides" "$tree/usr/share/lintian/overrides/$name"
	fi
	if [ -f "$here/$name.apparmor" ]; then
		install -Dm0644 "$here/$name.apparmor" "$tree/etc/apparmor.d/$name"
	fi

	local elf shlibs private=() elves=()
	while IFS= read -r elf; do elves+=("$elf"); done \
		< <(find "$tree/usr/lib" -type f -exec sh -c 'head -c4 "$1" | grep -q ELF' _ {} \; -print | sort)
	[ ! -d "$tree/usr/lib/wallarium/cef158" ] || private=("-l$tree/usr/lib/wallarium/cef158")
	mkdir -p "$work/shlibs/debian"
	: > "$work/shlibs/debian/control"
	shlibs=$(cd "$work/shlibs" && dpkg-shlibdeps -O "${private[@]}" "${elves[@]}" | sed -n 's/^shlibs:Depends=//p')
	[ -n "$shlibs" ]

	mkdir -p "$tree/DEBIAN"
	(cd "$tree" && find . -path ./DEBIAN -prune -o -type f -printf '%P\0' | sort -z | xargs -0 md5sum) \
		> "$work/md5sums"
	sed -e "s|@VERSION@|$version|" -e "s|@SHLIBS@|$shlibs|" \
		-e "s|@SIZE@|$(du -sk --apparent-size --exclude=DEBIAN "$tree" | cut -f1)|" \
		"$here/$name.control" > "$tree/DEBIAN/control"
	mv "$work/md5sums" "$tree/DEBIAN/md5sums"
	local script
	for script in postinst prerm postrm; do
		[ ! -f "$here/$name.$script" ] || install -m0755 "$here/$name.$script" "$tree/DEBIAN/$script"
	done
	if [ -d "$tree/etc" ]; then
		(cd "$tree" && find etc -type f -printf '/%p\n' | sort) > "$tree/DEBIAN/conffiles"
	fi
	dpkg-deb --root-owner-group -Zxz --build "$tree" "$file"
	finish "$file"
}

# NAME STAGE VERSION: the staged tree as an rpm; rpm finds the library dependencies itself.
make_rpm() {
	local name=$1 file=$1-$3-$release.x86_64.rpm
	rpmbuild -bb --quiet --define "_topdir $work/rpm" --define "stage $2" \
		${cef_source:+--define "cef_source $cef_source"} \
		--define "pkg_version $3" --define "pkg_release $release" "$here/$name.spec"
	mv "$work/rpm/RPMS/x86_64/$file" "/out/$file"
	finish "/out/$file"
}

finish() {
	(cd /out && sha256sum "$(basename "$1")" > "$(basename "$1").sha256")
	echo "built $(basename "$1")"
}

# --- wallarium: aur-bin-update checks the archive against its .sha256 and sets the version.
cp -R "$aur/wallarium-bin" "$work/wallarium-bin"
python3 /src/tools/package.py aur-bin-update --archive "$archive" --pkgdir "$work/wallarium-bin"
version=$(sed -n 's/^pkgver=//p' "$work/wallarium-bin/PKGBUILD")
mkdir "$work/src"
tar --zstd -xf "$archive" --no-same-owner -C "$work/src"
SOURCE_DATE_EPOCH=$(stat -c %Y "$work/src/wallarium-$version-x86_64-linux/release-info.json")
export SOURCE_DATE_EPOCH
bash "$here/stage.sh" "$work/wallarium-bin" "$work/src" "$work/stage" wallarium
make_deb wallarium "$work/stage" "$version"
make_rpm wallarium "$work/stage" "$version"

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
make_deb wallarium-cef158 "$work/cef-stage" "$version"
make_rpm wallarium-cef158 "$work/cef-stage" "$version"
