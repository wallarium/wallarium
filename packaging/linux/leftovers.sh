# shellcheck shell=sh disable=SC2154
# Sourced by install.sh and uninstall.sh; both define say(), die(), $python and $data_home.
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

# One installation or removal at a time. Takes the lock on descriptor 9 for the rest of this script and hands it to
# package.py; tools/package.py: install_lock. The lock belongs to the open file, so that of $python stays with us.
lock_installation() {
	mkdir -p "$data_home/wallarium"
	install_lock=$data_home/wallarium/.install-lock
	exec 9>>"$install_lock"
	"$python" -I - "$install_lock" <<'EOF' || die "nothing changed"
import fcntl, os, sys
try:
    fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
    # A removal takes the file away at its end, and then a lock on it stops nobody.
    held = os.path.samestat(os.fstat(9), os.lstat(sys.argv[1]))
except (BlockingIOError, FileNotFoundError):
    held = False
if not held:
    sys.exit("another installation or removal of Wallarium is running; wait for its end and retry")
EOF
	WALLARIUM_INSTALL_LOCK_FD=9
	export WALLARIUM_INSTALL_LOCK_FD
}
