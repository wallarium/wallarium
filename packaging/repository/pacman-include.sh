#!/bin/sh
# In the package wallarium-repository as /usr/share/libalpm/scripts/wallarium-repository:
#   wallarium-repository add      adds the line to pacman.conf that includes the repository; install.sh runs it
#   wallarium-repository remove   takes it out; a hook runs it before the package goes, and pacman stops when it
#                                 fails: pacman does not start when a file that it includes is missing
# pacman.conf may be a link, and its owner and mode are the administrator's.
set -u

line='Include = /etc/pacman.d/wallarium.conf'
pattern='^[[:space:]]*Include[[:space:]]*=[[:space:]]*/etc/pacman\.d/wallarium\.conf[[:space:]]*$'
fail() { echo "wallarium-repository: ${file:-/etc/pacman.conf} could not be changed" >&2; exit 1; }
file=$(readlink -f /etc/pacman.conf) && [ -s "$file" ] || fail
grep -q "$pattern" "$file"
case ${1:-}$? in
add0 | remove1) ;;
add1)
	size=$(stat -c %s "$file") || fail
	if { [ -z "$(tail -c 1 "$file")" ] || echo; } >>"$file" && printf '%s\n' "$line" >>"$file" &&
		[ "$(tail -n 1 "$file")" = "$line" ]; then
		exit 0
	fi
	truncate -s "$size" "$file"
	fail
	;;
remove0)
	new=$(mktemp "$file.XXXXXX") || fail
	if cp --attributes-only --preserve=all "$file" "$new" && grep -v "$pattern" "$file" >"$new" &&
		[ "$(grep -v "$pattern" "$file" | cksum)" = "$(cksum <"$new")" ] && mv -f "$new" "$file" &&
		! grep -q "$pattern" "$file"; then
		exit 0
	fi
	rm -f "$new"
	fail
	;;
*) fail ;;
esac
