#!/bin/sh
# Remove what install.sh installed. Settings and what the service remembers stay unless --purge is given.
set -eu

CEF_VERSION=158.0.7
UNIT=wallarium.service
NIRI_BEGIN='// BEGIN wallarium tray'

say() { printf '%s\n' "$*"; }
warn() { printf 'uninstall.sh: warning: %s\n' "$*" >&2; }
die() { printf 'uninstall.sh: %s\n' "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: ./uninstall.sh [options]

Stops the Wallarium service and the tray and removes the installed releases, the launcher,
the user unit, menu entries, icons and the browser runtime. Your settings,
the chosen wallpapers among them, and caches stay unless --purge is given.

  --purge             also remove your settings (config.toml), what Wallarium remembers and caches
  --systemctl PATH    systemctl binary to use (default: from PATH)
  -h, --help          show this help
EOF
}

purge=0 systemctl=''
while [ $# -gt 0 ]; do
	case $1 in
	--purge) purge=1 ;;
	--systemctl) [ $# -ge 2 ] || die "--systemctl needs a path"; systemctl=$2; shift ;;
	-h | --help) usage; exit 0 ;;
	*) usage >&2; die "unknown option: $1" ;;
	esac
	shift
done
case ${systemctl:-/} in /*) ;; *) die "--systemctl needs an absolute path" ;; esac
sysctl=${systemctl:-systemctl}

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
[ -f "$here/share/installer/leftovers.sh" ] || die "run uninstall.sh from the unpacked wallarium archive"
case ${HOME:-} in /?*) ;; *) die "HOME must be an absolute path" ;; esac
data_home=${XDG_DATA_HOME:-}
case $data_home in /*) ;; *) data_home=$HOME/.local/share ;; esac
config_home=${XDG_CONFIG_HOME:-}
case $config_home in /*) ;; *) config_home=$HOME/.config ;; esac
cache_home=${XDG_CACHE_HOME:-}
case $cache_home in /*) ;; *) cache_home=$HOME/.cache ;; esac
state_home=${XDG_STATE_HOME:-}
case $state_home in /*) ;; *) state_home=$HOME/.local/state ;; esac
opt=$HOME/.local/opt/wallarium
bin_dir=$HOME/.local/bin
launcher=$bin_dir/wallarium-session
unit=$config_home/systemd/user/$UNIT
niri_config=$config_home/niri/config.kdl

remove() {
	if [ -e "$1" ] || [ -L "$1" ]; then
		rm -rf "$1"
		say "removed $1"
	fi
}

# Remove $1 from the data directory, and the folders above it that this leaves empty.
remove_data() {
	{ [ -e "$1" ] || [ -L "$1" ]; } || return 0
	remove "$1"
	dir=$(dirname "$1")
	while [ "$dir" != "$data_home" ] && rmdir "$dir" 2>/dev/null; do dir=$(dirname "$dir"); done
}

# Remove the whole folder $1, naming first what in it is not as in the folder $2 of the release, if that is known.
remove_folder() {
	if [ -n "$release" ] && [ -d "$1" ] && [ ! -L "$1" ]; then
		find "$1" ! -type d | while IFS= read -r file; do
			if [ ! -L "$file" ] && cmp -s "$file" "$release/$2/${file##*/}"; then continue; fi
			say "removing $file too: changed or added since the installation"
		done
	fi
	remove_data "$1"
}

python=$(command -v python3 2>/dev/null || true)
# shellcheck source=packaging/linux/leftovers.sh
. "$here/share/installer/leftovers.sh"
if [ -n "$python" ]; then
	lock_installation
else
	warn "python3 not found: whether an installation is running now was not checked"
fi

# The release the launcher runs, if it is one of ours.
release=''
if [ -f "$launcher" ]; then
	engine=$(sed -n "s/^engine='\(.*\)'$/\1/p" "$launcher")
	case $engine in "$opt"/releases/*/bin/wallarium) release=${engine%/bin/wallarium} ;; esac
	[ -d "$release" ] || release=''
fi

if command -v "$sysctl" >/dev/null 2>&1; then
	if "$sysctl" --user stop "$UNIT" 2>/dev/null; then
		case ${XDG_RUNTIME_DIR:-} in
		/*)
			runtime=${XDG_RUNTIME_DIR%/}/wallarium
			if [ ! -L "$runtime" ]; then remove "$runtime/store"; fi
			;;
		esac
	else
		warn "systemctl --user stop $UNIT failed"
	fi
else
	warn "systemctl not found; the service was not stopped"
fi

# First what goes in any case, so that gui-uninstall does not report it as left in place.
remove_folder "$data_home/gnome-shell/extensions/wallarium@wallarium.github.io" \
	share/gnome-shell/extensions/wallarium@wallarium.github.io
remove_folder "$data_home/plasma/wallpapers/io.github.wallarium" share/gui/plasma
remove "$data_home/wallarium/install.json"
if [ -z "$release" ] || [ "$purge" = 1 ]; then
	remove_data "$data_home/icons/hicolor/scalable/apps/wallarium.svg"
	for size in 22 32 48 64 128 256; do
		remove_data "$data_home/icons/hicolor/${size}x${size}/apps/wallarium.png"
	done
fi
if [ -n "$release" ] && [ -n "$python" ] && [ -f "$release/share/installer/package.py" ]; then
	set -- gui-uninstall
	if [ -f "$niri_config" ] && grep -qF "$NIRI_BEGIN" "$niri_config"; then set -- "$@" --niri-autostart; fi
	"$python" -I -B "$release/share/installer/package.py" "$@" || warn "gui-uninstall failed; removing the menu entries directly"
fi
# Whatever gui-uninstall left: entries that point into our releases, install records.
for name in wallarium-picker.desktop wallarium-tray.desktop; do
	entry=$data_home/applications/$name
	if [ -f "$entry" ] && grep -q "^X-Wallarium-Release=$opt/releases/" "$entry"; then remove_data "$entry"; fi
done
remove_leftovers "$data_home/wallarium"
remove "$data_home/wallarium/engine-install-pending.json"
remove "$data_home/wallarium/gui-install.json"
remove "$data_home/wallarium/.gui-install.lock" # of releases before this lock covered all

if [ -f "$launcher" ] && grep -q "^engine='$opt/releases/" "$launcher"; then remove "$launcher"; fi
for name in wallarium wallarium-picker wallarium-tray; do
	link=$bin_dir/$name
	case $(readlink "$link" 2>/dev/null || true) in "$opt"/*) remove "$link" ;; esac
done
if [ -f "$unit" ] && grep -q 'wallarium-session serve$' "$unit"; then remove "$unit"; fi
[ -d "$unit.d" ] && warn "$unit.d is left in place (not written by install.sh)"
if command -v "$sysctl" >/dev/null 2>&1; then
	"$sysctl" --user daemon-reload 2>/dev/null || warn "systemctl --user daemon-reload failed"
fi

remove "$opt"
# The browser runtime, and that of releases before 0.1.0.
for name in "cef158-$CEF_VERSION" cef135-135.0.17; do
	if [ -d "$data_home/wallarium/runtime/$name" ]; then remove_runtime "$data_home/wallarium/runtime/$name"; fi
done
remove_partial_runtimes "$data_home/wallarium/runtime"
rmdir "$data_home/wallarium/runtime" 2>/dev/null || true

# The folder with the lock goes last: from there on another installation may start.
if [ "$purge" = 1 ]; then
	remove "$config_home/wallarium"
	remove "$state_home/wallarium"
	remove "$HOME/.local/state/wallarium" # the service's, wherever XDG_STATE_HOME points
	remove "$HOME/.local/state/wallarium-store"
	remove "$cache_home/wallarium"
	remove "$data_home/wallarium"
else
	rm -f "$data_home/wallarium/.install-lock"
	rmdir "$data_home/wallarium" 2>/dev/null || true
	say "kept your settings ($config_home/wallarium/config.toml) and what Wallarium remembers (~/.local/state/wallarium); --purge removes them"
fi
say "a running picker is not stopped; close its window"
say "Wallarium removed."
