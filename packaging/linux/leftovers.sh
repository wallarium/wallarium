# shellcheck shell=sh
# Sourced by install.sh and uninstall.sh; both define say().
# install.sh works in <data directory>/.install.<its PID>.XXXXXX and removes it when it ends, but
# not when it is killed; the unpacked browser runtime leaves up to 1.5 GB there.

# Remove the browser runtime $1 so that an interrupted removal never leaves a directory that looks
# installed: under its own name it is whole or gone.
remove_runtime() {
	rm -rf "$1.partial"
	mv "$1" "$1.partial"
	rm -rf "$1.partial"
	say "removed $1"
}

# Remove what an interrupted copy or removal of a browser runtime left in the directory $1.
remove_partial_runtimes() {
	for left in "$1"/cef[0-9]*-*.partial; do
		[ -d "$left" ] || continue
		rm -rf "$left"
		say "removed $left"
	done
}

# Remove the work directories of ended installers in $1: this user's directories (never links) of
# exactly that name. A living PID keeps its directory, also when the PID was reused since: the next
# run removes it.
remove_leftovers() {
	find "$1" -maxdepth 1 -type d -user "$(id -u)" -name '.install.*.??????' 2>/dev/null |
		while IFS= read -r left; do
			owner=${left##*/.install.}
			owner=${owner%.*}
			case $owner in '' | *[!0-9]*) continue ;; esac
			if kill -0 "$owner" 2>/dev/null; then continue; fi
			rm -rf "$left"
			say "removed $left of an interrupted installation"
		done
}
