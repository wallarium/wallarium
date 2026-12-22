# shellcheck shell=sh
# Sourced by install.sh and uninstall.sh; both define say().
# install.sh works in <data directory>/.install.<its PID>.XXXXXX and removes it when it ends, but
# not when it is killed; the unpacked browser runtime leaves up to 1.5 GB there.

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
