#!/bin/sh
# Install or update Wallarium from this unpacked archive into the home directory, without root:
#   ~/.local/opt/wallarium/releases/<release>   binaries and data of this archive
#   ~/.local/bin/wallarium-session              service launcher (engine-install)
#   ~/.config/systemd/user/wallarium.service    user unit, not enabled
#   ~/.local/share/wallarium/install.json       paths the manager, picker and tray read
#   ~/.local/share/plasma/wallpapers/...        wallpaper type for KDE Plasma
#   ~/.local/share/gnome-shell/extensions/wallarium@wallarium.github.io   only where GNOME Shell is installed
#   ~/.local/share/wallarium/runtime/cef158-*   browser runtime for Web wallpapers (unless --no-cef)
# Running it again, from this or a newer archive, updates the installation.
set -eu
# The engine runs programs only from directories nobody else can write to; Ubuntu's default umask is 002.
umask 022

CEF_VERSION=158.0.7
CEF_DIST=cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linux64_minimal
CEF_URL=https://cef-builds.spotifycdn.com/cef_binary_158.0.7%2Bg8900448%2Bchromium-158.0.8127.108_linux64_minimal.tar.bz2
CEF_SHA256=c3000d1c405d083ecc8607908a1c211a1ea069c208a129de32d1fdf462381085
CEF_SIZE=339832832
CEF_MARKER=.wallarium-cef-sha256
# A download without data for this many seconds is started again from where it stopped.
DOWNLOAD_STALL=25
# Attempts in a row that get no further, and attempts in all.
DOWNLOAD_ATTEMPTS=10
DOWNLOAD_LIMIT=100
# The browser runtime of releases before 0.1.0, which do not name it in release-info.json.
CEF_BEFORE_0_1_0=135.0.17
UNIT=wallarium.service
GNOME_EXTENSION=wallarium@wallarium.github.io
GUI_LINKS='wallarium wallarium-picker wallarium-tray'

say() { printf '%s\n' "$*"; }
warn() { printf 'install.sh: warning: %s\n' "$*" >&2; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: ./install.sh [options]

Installs Wallarium into your home directory (no root). Run it again from a
newer archive to update.

  --no-cef            do not download the browser runtime; Web wallpapers stay unavailable
  --cef-archive FILE  use an already downloaded CEF archive (its SHA-256 is still checked)
  --no-start          do not start the service or the tray; the niri config is not touched
  --niri-autostart    start the tray from the niri config (spawn-at-startup block)
  --skip-checks       do not check system dependencies
  --systemctl PATH    systemctl binary to use (default: from PATH)
  -h, --help          show this help
EOF
}

with_cef=1 start=1 checks=1 niri=0 systemctl='' cef_archive=''
while [ $# -gt 0 ]; do
	case $1 in
	--no-cef) with_cef=0 ;;
	--cef-archive) [ $# -ge 2 ] || die "--cef-archive needs a file"; cef_archive=$2; shift ;;
	--no-start) start=0 ;;
	--niri-autostart) niri=1 ;;
	--skip-checks) checks=0 ;;
	--systemctl) [ $# -ge 2 ] || die "--systemctl needs a path"; systemctl=$2; shift ;;
	-h | --help) usage; exit 0 ;;
	*) usage >&2; die "unknown option: $1" ;;
	esac
	shift
done
[ "$niri" = 0 ] || [ "$start" = 1 ] || die "--niri-autostart and --no-start contradict each other"
[ "$with_cef" = 1 ] || [ -z "$cef_archive" ] || die "--cef-archive and --no-cef contradict each other"
case $cef_archive in '' | /*) ;; *) cef_archive=$(pwd)/$cef_archive ;; esac
case ${systemctl:-/} in /*) ;; *) die "--systemctl needs an absolute path" ;; esac
sysctl=${systemctl:-systemctl}

case ${HOME:-} in /?*) ;; *) die "HOME must be an absolute path" ;; esac
data_home=${XDG_DATA_HOME:-}
case $data_home in /*) ;; *) data_home=$HOME/.local/share ;; esac
config_home=${XDG_CONFIG_HOME:-}
case $config_home in /*) ;; *) config_home=$HOME/.config ;; esac
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
releases=$HOME/.local/opt/wallarium/releases
cef_dir=$data_home/wallarium/runtime/cef158-$CEF_VERSION
bin_dir=$HOME/.local/bin
launcher=$bin_dir/wallarium-session

[ -f "$here/release-info.json" ] && [ -d "$here/bin" ] && [ -f "$here/share/installer/package.py" ] && [ -f "$here/share/installer/leftovers.sh" ] ||
	die "run install.sh from the unpacked wallarium archive ($here has no release-info.json, bin/ or share/installer/)"
release_id=$(sed -n 's/^  "release": "\([A-Za-z0-9][A-Za-z0-9._+-]*\)",\{0,1\}$/\1/p' "$here/release-info.json")
[ -n "$release_id" ] || die "$here/release-info.json has no release id"
glibc_floor=$(sed -n 's/^  "glibc": "\([0-9.]*\)",\{0,1\}$/\1/p' "$here/release-info.json")
[ -n "$glibc_floor" ] || die "$here/release-info.json names no glibc version"
release=$releases/$release_id

# ---------------------------------------------------------------- dependencies

missing='' notes=''
need() { missing="$missing
  - $1"; }
note() { notes="$notes
  - $1"; }

find_lib() {
	for ldconfig in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
		if command -v "$ldconfig" >/dev/null 2>&1; then
			if "$ldconfig" -p 2>/dev/null | awk '{print $1}' | grep -qx "$1"; then return 0; fi
			break
		fi
	done
	for dir in /usr/lib /usr/lib64 /lib /lib64 /usr/lib/x86_64-linux-gnu /lib/x86_64-linux-gnu /usr/local/lib; do
		[ -e "$dir/$1" ] && return 0
	done
	return 1
}

# The same tool the engine takes (WLR_TOOL_BWRAP overrides it there too).
bwrap=${WLR_TOOL_BWRAP:-/usr/bin/bwrap}

# Starts a program in the namespaces and mounts of the browser sandbox, and in it a second sandbox:
# the browser isolates its own processes with nested namespaces, which AppArmor may refuse separately.
# Only Web wallpapers need this, so a refusal is a warning.
check_web_sandbox() {
	refusal=$("$bwrap" --unshare-all --die-with-parent --new-session --clearenv --ro-bind /usr /usr \
		--symlink usr/lib /lib --symlink usr/lib64 /lib64 --proc /proc --dev /dev --tmpfs /tmp \
		--ro-bind "$bwrap" "$bwrap" "$bwrap" --unshare-user --unshare-pid --ro-bind / / /usr/bin/true 2>&1) && return
	hint=''
	if [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null)" = 1 ]; then
		hint=" AppArmor restricts user namespaces here and bwrap needs a profile: see 'Web wallpapers on Ubuntu' in https://github.com/wallarium/wallarium/blob/main/docs/user/install.md"
	fi
	note "bubblewrap cannot create a sandbox ($(printf '%s' "${refusal:-no message}" | head -n1)): Web wallpapers will not start; scenes and videos are not affected.$hint"
}

check_dependencies() {
	[ "$(uname -m)" = x86_64 ] || need "an x86_64 machine (this is $(uname -m))"
	glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p')
	if [ "$(printf '%s\n' "$glibc_floor" "${glibc:-0}" | sort -V | head -n1)" != "$glibc_floor" ]; then
		need "glibc $glibc_floor or newer (this system has ${glibc:-another C library}): Ubuntu 24.04, Debian 13, a current Fedora or Arch; on older systems build from source"
	fi
	python=$(command -v python3 2>/dev/null || true)
	if [ -z "$python" ] || ! "$python" -c 'import sys; sys.exit(sys.version_info < (3, 9))' 2>/dev/null; then
		need "python3 >= 3.9: runs the installer (package python / python3)"
	fi
	find_lib libvulkan.so.1 ||
		need "Vulkan loader libvulkan.so.1 and a Vulkan driver: render wallpapers (Arch: vulkan-icd-loader, Debian/Ubuntu: libvulkan1 mesa-vulkan-drivers, Fedora: vulkan-loader mesa-vulkan-drivers)"
	find_lib libpulse.so.0 ||
		need "libpulse.so.0: wallpaper sound and audio visualizers (Arch: libpulse, Debian/Ubuntu: libpulse0, Fedora: pulseaudio-libs)"
	for tool in ffmpeg ffprobe; do
		[ -x /usr/bin/$tool ] ||
			need "/usr/bin/$tool: video wallpapers and scene sound; the engine runs it from /usr/bin only (package ffmpeg; Fedora: ffmpeg-free or ffmpeg from RPM Fusion)"
	done
	if [ "$with_cef" = 1 ]; then
		if [ -x "$bwrap" ]; then check_web_sandbox
		else need "$bwrap: sandbox of the browser (package bubblewrap, or pass --no-cef to go without Web wallpapers)"; fi
	fi
	{ [ -x /usr/bin/timeout ] && [ -x /usr/bin/sh ]; } ||
		need "/usr/bin/timeout and /usr/bin/sh (coreutils and a POSIX shell)"
	if ! command -v "$sysctl" >/dev/null 2>&1; then
		need "systemctl: the engine runs as a systemd user service"
	elif ! "$sysctl" --user show-environment >/dev/null 2>&1; then
		need "a running systemd user manager ('systemctl --user' fails; log in through a systemd session)"
	fi
	[ "$(stat -fc %T /sys/fs/cgroup 2>/dev/null || true)" = cgroup2fs ] ||
		need "cgroup v2 on /sys/fs/cgroup (unified hierarchy): the manager confines wallpaper processes with it"

	# The loader is often installed without a driver: a minimal Fedora has no mesa-vulkan-drivers.
	set -- /usr/share/vulkan/icd.d/*.json /etc/vulkan/icd.d/*.json /usr/local/share/vulkan/icd.d/*.json
	found=0
	for icd in "$@"; do [ ! -f "$icd" ] || found=1; done
	[ "$found" = 1 ] ||
		note "no Vulkan driver found in /usr/share/vulkan/icd.d: wallpapers do not start without one (Arch: vulkan-intel, vulkan-radeon or nvidia-utils, Debian/Ubuntu/Fedora: mesa-vulkan-drivers, or the NVIDIA driver)"
	find_lib libwayland-client.so.0 || note "libwayland-client.so.0 not found: needed on Wayland (package wayland / libwayland-client0)"
	find_lib libxkbcommon.so.0 || note "libxkbcommon.so.0 not found: the picker needs it (package libxkbcommon / libxkbcommon0)"
	if [ -z "${WAYLAND_DISPLAY:-}" ]; then
		for lib in libxkbcommon-x11.so.0 libX11.so.6 libX11-xcb.so.1 libXcursor.so.1 libXi.so.6 libXrender.so.1; do
			find_lib "$lib" || note "$lib not found: the picker needs it on X11 (Arch: libxkbcommon-x11 libx11 libxcursor libxi libxrender, Debian/Ubuntu: libxkbcommon-x11-0 libx11-6 libx11-xcb1 libxcursor1 libxi6 libxrender1, Fedora: libxkbcommon-x11 libX11 libX11-xcb libXcursor libXi libXrender)"
		done
	fi
	find_lib libEGL.so.1 || note "libEGL.so.1 not found: the picker needs EGL (package libglvnd / libegl1)"
	if command -v ldd >/dev/null 2>&1; then
		for binary in "$here"/bin/*; do
			unresolved=$(ldd "$binary" 2>/dev/null | sed -n 's/^[[:space:]]*\([^[:space:]]*\) => not found$/\1/p' | tr '\n' ' ')
			[ -z "$unresolved" ] || note "$(basename "$binary") cannot find: $unresolved"
		done
	fi
	if [ "$with_cef" = 1 ] && [ -z "$cef_archive" ] && ! [ -f "$cef_dir/$CEF_MARKER" ]; then
		command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 ||
			need "curl or wget: downloads the browser runtime (or pass --no-cef / --cef-archive FILE)"
	fi
	if [ "$with_cef" = 1 ]; then
		command -v bzip2 >/dev/null 2>&1 || need "bzip2: unpacks the browser runtime (or pass --no-cef)"
		command -v strip >/dev/null 2>&1 || need "strip: removes 1.2 GB of symbols from the browser runtime, which does not start with them (package binutils, or pass --no-cef)"
	fi
	command -v sha256sum >/dev/null 2>&1 || need "sha256sum (coreutils)"

	[ -z "$notes" ] || printf 'install.sh: warnings (the matching features may not work):%s\n' "$notes" >&2
	if [ -n "$missing" ]; then
		printf 'install.sh: missing dependencies:%s\nInstall them and run install.sh again (--skip-checks skips this check).\n' "$missing" >&2
		exit 1
	fi
}

if [ "$checks" = 1 ]; then
	check_dependencies
	say "dependencies: ok"
else
	python=$(command -v python3 2>/dev/null || true)
	[ -n "$python" ] || die "python3 not found: it runs the installer"
fi

work=''
cleanup() { [ -z "$work" ] || rm -rf "$work"; }
trap cleanup EXIT
trap 'exit 130' INT TERM
# Next to the installed files, not in /tmp: the unpacked browser runtime takes 1.5 GB, and /tmp is
# often a tmpfs of half the memory with a quota per user.
mkdir -p "$data_home/wallarium"
chmod 0700 "$data_home/wallarium"
# shellcheck source=packaging/linux/leftovers.sh
. "$here/share/installer/leftovers.sh"
remove_leftovers "$data_home/wallarium"
work=$(mktemp -d "$data_home/wallarium/.install.$$.XXXXXX")

# Takes group and world write access off the user's own directories from HOME down to $1, which
# is under it: under umask 002 any program may have created ~/.local writable by the group.
protect_path() {
	dir=$1
	while :; do
		if [ -d "$dir" ] && [ -O "$dir" ] && [ -n "$(find "$dir/" -maxdepth 0 -perm /022)" ]; then
			chmod go-w "$dir"
			say "removed group and world write access from $dir: the engine refuses to run programs below it otherwise"
		fi
		case $dir in "$HOME" | /) return ;; esac
		dir=$(dirname "$dir")
	done
}

own_dir() {
	mkdir -p "$1"
	case $1 in "$HOME"/*) protect_path "$1" ;; esac
}

# ---------------------------------------------------------------- CEF

size() { wc -c 2>/dev/null <"$1" || echo 0; }

free_space() { printf '%s MB free on this disk' "$(df -Pm "$1" | awk 'NR == 2 { print $4 }')"; }

# Downloads the CEF archive to $1; without it, download_error says why. A connection that hangs or breaks
# is replaced by a new one, which continues the file where the server can do that. Attempts in a row that
# do not get further than any before are counted, so a slow network gets there and a server that only ever
# starts from the beginning does not keep the installer for ever.
download() {
	: >"$1"
	best=0 attempt=1 total=1
	continue=--continue
	# wget2 appends an answer that starts from the beginning to the part it has.
	case $(wget --version 2>/dev/null | head -n1) in *[Ww]get2*) continue=--no-continue ;; esac
	elsewhere="download the file another way and pass it with --cef-archive FILE, or install without Web wallpapers for now: --no-cef"
	while :; do
		status=0 refused='' unwritable=''
		if command -v curl >/dev/null 2>&1; then
			answer=$(curl -fL -C - --connect-timeout "$DOWNLOAD_STALL" --speed-limit 1024 --speed-time "$DOWNLOAD_STALL" \
				-w '%{http_code}' -o "$1" "$CEF_URL") || status=$?
			case $status in
			22) case $answer in 408 | 429 | 5??) ;; *) refused="the server answered HTTP $answer" ;; esac ;;
			23) unwritable=1 ;;
			# The server cannot continue a file: from the beginning.
			33) : >"$1" ;;
			esac
		else
			wget "$continue" --tries=1 --timeout="$DOWNLOAD_STALL" -O "$1" "$CEF_URL" || status=$?
			case $status in
			3) unwritable=1 ;;
			8) refused="the server refused the file, its answer is above; for a 5xx answer run the installer again later" ;;
			esac
		fi
		now=$(size "$1")
		[ "$now" != "$CEF_SIZE" ] || return 0
		if [ -n "$unwritable" ]; then
			download_error="cannot write $1 ($(free_space "$1"))"
			return 1
		fi
		if [ "$now" -gt "$CEF_SIZE" ]; then
			refused="the server sent more than the $CEF_SIZE bytes of the file"
		elif [ "$status" = 0 ]; then
			# Another file, such as the login page of a network; wget2 also ends like this on a full disk.
			refused="the download ended with $now of $CEF_SIZE bytes ($(free_space "$1"))"
		fi
		if [ -n "$refused" ]; then
			download_error="$refused. To go on, $elsewhere"
			return 1
		fi
		if [ "$now" -gt "$best" ]; then best=$now attempt=1; else attempt=$((attempt + 1)); fi
		total=$((total + 1))
		if [ "$attempt" -gt "$DOWNLOAD_ATTEMPTS" ] || [ "$total" -gt "$DOWNLOAD_LIMIT" ]; then
			download_error="stopped at $((best / 1048576)) MB after $((total - 1)) attempts. Check the network and run install.sh again, $elsewhere"
			return 1
		fi
		say "the download stopped at $((now / 1048576)) MB; trying again (attempt $attempt of $DOWNLOAD_ATTEMPTS)"
		sleep 1
	done
}

install_cef() {
	if [ -f "$cef_dir/$CEF_MARKER" ] && [ "$(cat "$cef_dir/$CEF_MARKER")" = "$CEF_SHA256" ]; then
		own_dir "$(dirname "$cef_dir")"
		say "CEF $CEF_VERSION already installed: $cef_dir"
		return
	fi
	archive=$cef_archive
	if [ -z "$archive" ]; then
		archive=$work/cef.tar.bz2
		say "downloading CEF $CEF_VERSION (about 340 MB): $CEF_URL"
		download "$archive" || die "CEF download failed: $download_error"
	fi
	[ -f "$archive" ] || die "CEF archive not found: $archive"
	sum=$(sha256sum "$archive" | cut -d' ' -f1)
	[ "$sum" = "$CEF_SHA256" ] ||
		die "CEF archive $archive has SHA-256 $sum, expected $CEF_SHA256; nothing was installed"
	say "CEF archive SHA-256 verified"
	mkdir "$work/cef"
	tar -xjf "$archive" -C "$work/cef" "$CEF_DIST/Release" "$CEF_DIST/Resources" \
		"$CEF_DIST/LICENSE.txt" "$CEF_DIST/CREDITS.html" || die "cannot unpack $archive"
	from=$work/cef/$CEF_DIST
	own_dir "$(dirname "$cef_dir")"
	stage=$cef_dir.partial
	rm -rf "$stage"
	mkdir -m 0700 "$stage" "$stage/locales"
	# What CEF loads, flat and without symlinks. chrome-sandbox is left out: the engine confines
	# CEF with bubblewrap.
	for file in Release/libcef.so Release/libvk_swiftshader.so; do
		cp "$from/$file" "$stage/" && chmod 0755 "$stage/$(basename "$file")"
	done
	for file in Release/v8_context_snapshot.bin Release/vk_swiftshader_icd.json Resources/icudtl.dat \
		Resources/resources.pak Resources/chrome_100_percent.pak Resources/chrome_200_percent.pak \
		LICENSE.txt CREDITS.html; do
		cp "$from/$file" "$stage/" && chmod 0644 "$stage/$(basename "$file")"
	done
	# The upstream libraries carry about 1.2 GB of symbols, and the engine refuses a runtime file above
	# 512 MiB.
	for file in libcef.so libvk_swiftshader.so; do
		strip --strip-unneeded "$stage/$file" || die "cannot remove the symbols of $file"
	done
	cp "$from"/Resources/locales/*.pak "$stage/locales/"
	chmod 0644 "$stage"/locales/*.pak
	printf '%s\n' "$CEF_SHA256" >"$stage/$CEF_MARKER"
	rm -rf "$cef_dir"
	mv "$stage" "$cef_dir"
	say "installed CEF $CEF_VERSION: $cef_dir"
}

# ---------------------------------------------------------------- release

# Every file under bin/ and share/ of directory $1 matches release-info.json, and nothing else is there.
verify_release() {
	"$python" -I -B - "$1" <<'EOF'
import hashlib, json, os, sys
root = sys.argv[1]
with open(os.path.join(root, "release-info.json"), encoding="utf-8") as stream:
    expected = json.load(stream)["sha256"]
actual = {}
for folder in ("bin", "share"):
    for parent, folders, names in os.walk(os.path.join(root, folder)):
        folders[:] = [name for name in folders if name != "__pycache__"]
        for name in names:
            path = os.path.join(parent, name)
            digest = hashlib.sha256()
            with open(path, "rb") as stream:
                for block in iter(lambda: stream.read(1 << 20), b""):
                    digest.update(block)
            actual[os.path.relpath(path, root)] = digest.hexdigest()
if actual != expected:
    wrong = sorted((set(actual) ^ set(expected)) | {k for k in set(actual) & set(expected) if actual[k] != expected[k]})
    sys.exit("differs from release-info.json: " + ", ".join(wrong[:8]))
EOF
}

install_release() {
	if [ -d "$release" ]; then
		verify_release "$release" ||
			die "$release exists but differs from this archive; run uninstall.sh or remove it by hand, then retry"
		own_dir "$releases"
		say "release $release_id already unpacked: $release"
		return
	fi
	verify_release "$here" || die "the unpacked archive is damaged: unpack it again"
	own_dir "$releases"
	stage=$releases/.$release_id.partial
	rm -rf "$stage"
	mkdir -m 0755 "$stage"
	cp -R "$here/bin" "$here/share" "$here/release-info.json" "$stage/"
	verify_release "$stage" || die "the copy in $stage is damaged"
	mv "$stage" "$release"
	say "unpacked release $release_id: $release"
}

# ---------------------------------------------------------------- steps

[ "$with_cef" = 0 ] || install_cef
install_release
own_dir "$bin_dir"
# The last release whose installation reached its end, as gui-install recorded it: the one to go back
# to. The launcher may name a later release that never came up.
completed=$("$python" -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["release"])' \
	"$data_home/wallarium/gui-install.json" 2>/dev/null || true)
installer=$release/share/installer/package.py

engine_start=$start
if [ "$start" = 1 ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
	engine_start=0
	if [ -n "${DISPLAY:-}" ]; then
		say "X11 session: the service is not started now; start it with: wallarium-session session"
	else
		say "no graphical session here: the service is not started; start it from your session: wallarium-session start"
	fi
fi
if [ "$engine_start" = 1 ]; then
	# The same session variables the launcher's 'start' passes, so the service finds the compositor.
	stale='' imported=''
	for name in WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE; do
		if eval "[ -n \"\${$name:-}\" ]"; then
			imported="$imported $name"
		else
			case $name in NIRI_SOCKET | SWAYSOCK | HYPRLAND_INSTANCE_SIGNATURE) stale="$stale $name" ;; esac
		fi
	done
	# shellcheck disable=SC2086 # names without spaces, one argument each
	[ -z "$stale" ] || "$sysctl" --user unset-environment $stale || true
	# shellcheck disable=SC2086
	"$sysctl" --user import-environment $imported || true
fi

set -- engine-install --release-dir "$release"
[ -z "$systemctl" ] || set -- "$@" --systemctl "$systemctl"
[ "$with_cef" = 0 ] || set -- "$@" --cef-runtime "$cef_dir"
[ "$engine_start" = 0 ] || set -- "$@" --start
if ! "$python" -I -B "$installer" "$@" 2>"$work/engine.err"; then
	cat "$work/engine.err" >&2
	die "engine-install failed"
fi

set -- gui-install --release-dir "$release"
[ "$with_cef" = 0 ] || set -- "$@" --cef-runtime "$cef_dir"
[ "$niri" = 0 ] || set -- "$@" --niri-autostart
[ "$start" = 1 ] || set -- "$@" --tray-autostart off --no-tray-restart
"$python" -I -B "$installer" "$@" || die "gui-install failed"

for name in $GUI_LINKS; do
	link=$bin_dir/$name
	if [ -e "$link" ] || [ -L "$link" ]; then
		case $(readlink "$link" 2>/dev/null || true) in
		"$HOME"/.local/opt/wallarium/*) ;;
		*) warn "$link exists and is not a link into $HOME/.local/opt/wallarium; left as it is"; continue ;;
		esac
	fi
	ln -sfn "$release/bin/$name" "$link"
done

# GNOME shows a wallpaper only through the extension. The Shell reads extensions at login, and
# switching one on is the user's choice.
gnome=''
if command -v gnome-shell >/dev/null 2>&1; then
	extension=$data_home/gnome-shell/extensions/$GNOME_EXTENSION
	gnome=current
	if ! diff -r "$release/share/gnome-shell/extensions/$GNOME_EXTENSION" "$extension" >/dev/null 2>&1; then
		gnome=new
		mkdir -p "$(dirname "$extension")"
		rm -rf "$extension"
		cp -R "$release/share/gnome-shell/extensions/$GNOME_EXTENSION" "$extension"
	fi
fi

# Keep this release and the last one installed completely before it. Without a record of that one, or
# when this release is installed again, it is not known which of the others to keep: all of them stay.
if [ -n "$completed" ] && [ "$completed" != "$release" ] && [ -f "$completed/release-info.json" ]; then
	for dir in "$releases"/*; do
		{ [ -d "$dir" ] && [ -f "$dir/release-info.json" ]; } || continue
		{ [ "$dir" = "$release" ] || [ "$dir" = "$completed" ]; } && continue
		rm -rf "$dir"
		say "removed old release $dir"
	done
fi

# Browser runtimes no remaining release works with. The one of the previous release stays, so that
# going back to it needs no download.
remove_partial_runtimes "$data_home/wallarium/runtime"
if "$python" -I -B - "$releases" "$CEF_BEFORE_0_1_0" >"$work/needed-cef" <<'EOF'
import json, pathlib, sys
for path in pathlib.Path(sys.argv[1]).glob("*/release-info.json"):
    print(json.loads(path.read_text("utf-8")).get("cef", sys.argv[2]))
EOF
then
	for dir in "$data_home"/wallarium/runtime/cef[0-9]*-*; do
		if [ -f "$dir/$CEF_MARKER" ] && ! grep -qxF -- "${dir##*-}" "$work/needed-cef"; then
			remove_runtime "$dir"
		fi
	done
else
	warn "a release-info.json in $releases cannot be read; no browser runtime was removed"
fi

say ""
say "Wallarium $release_id installed:"
say "  release   $release"
say "  launcher  $launcher"
say "  unit      $config_home/systemd/user/$UNIT (not enabled)"
if [ "$with_cef" = 1 ]; then say "  browser   $cef_dir"; else say "  browser   not changed (--no-cef): Web wallpapers work only with CEF $CEF_VERSION"; fi
say "Start the service from your graphical session: wallarium-session start"
case ":${XDG_CURRENT_DESKTOP:-}:" in
*:niri:*) say "  at login, in the niri config: spawn-at-startup \"wallarium-session\" \"start\"" ;;
*:Hyprland:*) say "  at login, in hyprland.lua: hl.on(\"hyprland.start\", function() hl.exec_cmd(\"wallarium-session session\") end)" ;;
*:sway:*) say "  at login, in the Sway config: exec wallarium-session session" ;;
*:KDE:*)
	say "  at login: https://github.com/wallarium/wallarium/blob/main/docs/user/install.md#start-with-your-session"
	say "  to see the desktop icons over the wallpaper, right-click the desktop, open \"Desktop and Wallpaper\""
	say "  and choose the wallpaper type \"Wallarium\""
	;;
*) say "  at login: https://github.com/wallarium/wallarium/blob/main/docs/user/install.md#start-with-your-session" ;;
esac
if [ -n "$gnome" ]; then
	say "GNOME (49 or newer) needs the Wallarium extension, installed in $extension:"
	[ "$gnome" = current ] || say "  log out and in, so that GNOME loads it"
	say "  gnome-extensions enable $GNOME_EXTENSION"
fi
say "Choose wallpapers in Wallarium from the applications menu (wallarium-picker)."
say "Remove: ./uninstall.sh"
# Wallpapers that are not shown, with what to do; the installation itself is complete.
if [ -s "$work/engine.err" ]; then
	cat "$work/engine.err" >&2
	[ -z "$notes" ] || printf 'The system check before the installation found:%s\n' "$notes" >&2
fi
case ":$PATH:" in *":$bin_dir:"*) ;; *) warn "$bin_dir is not in PATH; add it to run wallarium-session, wallarium-picker and wallarium-tray by name" ;; esac
