# shellcheck shell=bash disable=SC2154 # the script that reads this file sets the variables
# The three package formats, for build.sh and for packaging/repository/build_package.sh. They set:
#   here     the directory with NAME.control, NAME.spec and the scripts of the packages
#   work     a temporary directory; its path goes into the pacman packages
#   out      where the packages go
#   release  the release number of the packages
#   cef, cef_version, cef_source   the package with the browser runtime, or nothing
# and SOURCE_DATE_EPOCH.

# NAME STAGE VERSION: the staged tree as a deb.
make_deb() {
	local name=$1 tree=$work/deb/$1 version=$3-$release
	local file=$out/${name}_${version}_amd64.deb doc=$work/deb/$1/usr/share/doc/$1
	mkdir -p "$work/deb"
	cp -a "$2" "$tree"
	# Debian keeps licence texts in the doc directory; GPL-3 itself is in common-licenses.
	mkdir -p "$tree/usr/share/doc"
	if [ -d "$tree/usr/share/licenses" ]; then
		mv "$tree/usr/share/licenses/$name" "$doc"
		rmdir "$tree/usr/share/licenses"
	else
		mkdir "$doc"
	fi
	if [ "$name" != "$cef" ]; then
		rm -f "$doc/LICENSE"
		cp "$here/wallarium.copyright" "$doc/copyright"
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
	# Not as files of the package: Debian allows files in /etc only as conffiles, and about a changed conffile dpkg
	# asks a question that stops an update without a terminal. The scripts of the package put them there.
	if [ -d "$tree/etc" ]; then
		mkdir -p "$tree/usr/share/$name"
		mv "$tree/etc" "$tree/usr/share/$name/etc"
		[ "$(cd "$tree/usr/share/$name/etc" && find . -type f -printf '%P\n' | sort | tr '\n' ' ')" = \
			"$(sed -n "s/^files='\(.*\)'$/\1 /p" "$here/$name.postinst")" ] ||
			{ echo "$name.postinst does not name the files of $name in /etc" >&2; exit 1; }
	fi

	local elf shlibs='' private=() elves=()
	while IFS= read -r elf; do elves+=("$elf"); done \
		< <(find "$tree/usr" -type f -exec sh -c 'head -c4 "$1" | grep -q ELF' _ {} \; -print | sort)
	[ ! -d "$tree/usr/lib/wallarium/cef158" ] || private=("-l$tree/usr/lib/wallarium/cef158")
	if [ ${#elves[@]} -gt 0 ]; then
		mkdir -p "$work/shlibs/debian"
		: > "$work/shlibs/debian/control"
		shlibs=$(cd "$work/shlibs" && dpkg-shlibdeps -O "${private[@]}" "${elves[@]}" | sed -n 's/^shlibs:Depends=//p')
		[ -n "$shlibs" ]
	fi

	mkdir -p "$tree/DEBIAN"
	(cd "$tree" && find . -path ./DEBIAN -prune -o -type f -printf '%P\0' | sort -z | xargs -0 md5sum) \
		> "$work/md5sums"
	sed -e "s|@VERSION@|$version|" -e "s|@SHLIBS@|$shlibs|" \
		-e "s|@CEF@|$cef|" -e "s|@CEF_VERSION@|$cef_version|" \
		-e "s|@SIZE@|$(du -sk --apparent-size --exclude=DEBIAN "$tree" | cut -f1)|" \
		"$here/$name.control" > "$tree/DEBIAN/control"
	mv "$work/md5sums" "$tree/DEBIAN/md5sums"
	local script
	for script in preinst postinst prerm postrm; do
		[ ! -f "$here/$name.$script" ] || install -m0755 "$here/$name.$script" "$tree/DEBIAN/$script"
	done
	[ ! -f "$here/$name.triggers" ] || install -m0644 "$here/$name.triggers" "$tree/DEBIAN/triggers"
	dpkg-deb --root-owner-group -Zxz --build "$tree" "$file"
	finish "$file"
}

# NAME STAGE VERSION: the staged tree as an rpm; rpm finds the library dependencies itself.
make_rpm() {
	local name=$1 file=$1-$3-$release.x86_64.rpm
	rpmbuild -bb --quiet --define "_topdir $work/rpm" --define "stage $2" \
		${cef_source:+--define "cef_source $cef_source"} \
		${cef:+--define "cef $cef" --define "cef_version $cef_version"} \
		--define "pkg_version $3" --define "pkg_release $release" "$here/$name.spec"
	mv "$work/rpm/RPMS/x86_64/$file" "$out/$file"
	finish "$out/$file"
}

# NAME STAGE VERSION [RECIPE]: the staged tree as a pacman package. Dependencies, description and
# licence are those of the AUR recipe; the lines on standard input change what differs from it. STAGE.install, if
# it is there, lies next to the recipe as NAME.install.
make_pacman() {
	local name=$1 dir=$work/pacman/$1 file=$1-$3-$release-x86_64.pkg.tar.zst
	mkdir -p "$dir/out"
	{
		[ $# -lt 4 ] || printf '. %q\nunset -f prepare\n' "$4/PKGBUILD"
		printf 'pkgname=%s\npkgver=%s\npkgrel=%s\narch=(x86_64)\n' "$name" "$3" "$release"
		printf "url='https://github.com/wallarium/wallarium'\n"
		printf "options=('!strip' '!debug')\nsource=()\nsha256sums=()\ninstall=\n"
		cat
		printf 'package() { cp -a --no-preserve=ownership %q/. "$pkgdir"; }\n' "$2"
	} > "$dir/PKGBUILD"
	[ ! -f "$2.install" ] || cp "$2.install" "$dir/$name.install"
	{
		cat /etc/makepkg.conf
		printf 'PKGEXT=.pkg.tar.zst\nPKGDEST=%q\nCOMPRESSZST=(zstd -c -19 -T0 -)\n' "$dir/out"
		printf "PACKAGER='Wallarium <wallarium@users.noreply.github.com>'\n"
	} > "$dir/makepkg.conf"
	# makepkg refuses to run as root.
	chown -R nobody "$dir"
	(cd "$dir" && setpriv --reuid nobody --clear-groups env HOME="$dir" \
		makepkg --config "$dir/makepkg.conf" --nodeps)
	install -m0644 "$dir/out/$file" "$out/$file"
	rm -rf "$dir"
	finish "$out/$file"
}

finish() {
	(cd "$out" && sha256sum "$(basename "$1")" > "$(basename "$1").sha256")
	echo "built $(basename "$1")"
}
