#!/bin/sh
# Installs and updates Wallarium, live wallpapers for Linux: https://github.com/wallarium/wallarium
#
#   curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
#   wget -qO- https://wallarium.github.io/wallarium/install.sh | sh
#
# On Ubuntu, Debian, Fedora, Arch and systems based on them it adds the signed Wallarium repository and
# installs the packages, so later versions arrive with the updates of the system. Elsewhere, and
# without root, it installs the release archive into the home directory. It shows what it is going to do
# first. Options go after "sh -s --": see --help.

# The shell reads this block to its end before it runs anything: a download that broke off does nothing.
{
set -eu
umask 022

VERSION='0.2.0'
SITE=https://wallarium.github.io/wallarium
GITHUB=https://github.com/wallarium/wallarium
PACKAGES=https://github.com/wallarium/wallarium/releases/download/packages
ARCHIVES=https://github.com/wallarium/wallarium/releases/download
# The key that signs, and all that the repository was ever signed with.
FINGERPRINT='0B34559EB8D7CA80FD55A4DC1A26E9D96E18C945'
ALL_KEYS='0B34559EB8D7CA80FD55A4DC1A26E9D96E18C945'
# The package that adds the repository: name and SHA-256 of the file. After it the package manager checks
# everything with the keys from this package.
REPOSITORY_VERSION='1-1'
REPOSITORY_DEB='wallarium-repository_1-1_amd64.deb 5bb8de609db52032ea50d59b4a21dea61148986b5ade36be7fd85eaaaf155df4'
REPOSITORY_RPM='wallarium-repository-1-1.x86_64.rpm 9615a42c06b94512cbeeb2dd93c2acb4f677481063d5c11a035b630992a130d3'
REPOSITORY_PACMAN='wallarium-repository-1-1-x86_64.pkg.tar.zst b8fdff23115da7f704feb66068a06e49bae928e13bb172a0c146cdae326d350e'
ARCHIVE_SHA256='31d97883213d4e5df272b6060ff3b9585958de4db0e74330c9132a72c29ff292'
UNINSTALL_SHA256='ca5819cc738e71d03e151006c7472bc862e8dc8b55258e0e525fe69f2b6bc682'
LEFTOVERS_SHA256='f0af46aedecc5cf3d13e7fde7956a605349786c9093807b78d72f69c967fa6a6'
GLIBC=2.39
UNIT=wallarium.service
GUIDE=$GITHUB/blob/main/docs/user/install.md

REPOSITORY=wallarium-repository
# The keys of the installed package; a later one may have keys that this script does not know.
KEYS=/usr/share/wallarium-repository/keys
APT_KEY=/usr/share/keyrings/wallarium.asc
APT_SOURCE=/etc/apt/sources.list.d/wallarium.sources
RPM_KEY=/etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium
RPM_SOURCE=/etc/yum.repos.d/wallarium.repo
PACMAN_SOURCE=/etc/pacman.d/wallarium.conf
# From the package, like the source: adds and removes the line in pacman.conf that includes it.
PACMAN_INCLUDE=/usr/share/libalpm/scripts/wallarium-repository

say() { printf '%s\n' "$*"; }
warn() { printf 'Warning: %s\n' "$*" >&2; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Installs Wallarium, or updates it if it is installed.

  curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
  curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- OPTIONS

  --web, --no-web   with or without web wallpapers, which need a browser runtime. Without either, a
                    new installation asks, or takes it when there is no terminal to ask on; an update
                    keeps what is there
  --home            install the release archive into the home directory, without root and without a
                    repository; to update it, run the same command again
  --remove          remove Wallarium and its repository; settings and chosen wallpapers stay
  --yes             ask nothing
  --dry-run         only show what would be done
EOF
}

# ------------------------------------------------------------------ the system

# Prints apt, dnf or pacman: what the Wallarium packages of this system come with. Nothing for others.
find_family() {
	[ -r /etc/os-release ] || return 0
	names=$(. /etc/os-release && printf ' %s %s ' "${ID:-}" "${ID_LIKE:-}")
	# Systems whose /usr belongs to an image: packages do not last there or cannot be installed at all.
	[ ! -e /run/ostree-booted ] || return 0
	if awk '($2 == "/" || $2 == "/usr") && $4 ~ /(^|,)ro(,|$)/ { found = 1 } END { exit !found }' /proc/mounts; then
		return 0
	fi
	case $names in
	*' steamos '* | *' rhel '* | *' centos '* | *' suse '* | *' opensuse '*) ;;
	*' debian '* | *' ubuntu '*) ! command -v apt-get >/dev/null || echo apt ;;
	*' fedora '*) ! command -v dnf >/dev/null || echo dnf ;;
	*' arch '*) ! command -v pacman >/dev/null || echo pacman ;;
	esac
}

check_machine() {
	[ "$(uname -s)" = Linux ] || die "this script is for Linux; for other systems see $GITHUB#readme"
	[ "$(uname -m)" = x86_64 ] || die "Wallarium is built for x86_64, and this is $(uname -m)"
	glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc //p')
	[ "$(printf '%s\n' "$GLIBC" "${glibc:-0}" | sort -V | head -n1)" = "$GLIBC" ] ||
		die "Wallarium needs glibc $GLIBC or newer, and this system has ${glibc:-another C library}. It runs on Ubuntu 24.04, Debian 13, Fedora 44, Arch and newer. On an older system build it from source: $GITHUB#building-from-source"
}

# Prints the installed packages whose name matches the pattern $1.
installed() {
	case $family in
	# Also what an interrupted installation left.
	apt) dpkg-query -W -f '${db:Status-Status} ${Package}\n' "$1" 2>/dev/null | sed -n '/^not-installed \|^config-files /!s/^[^ ]* //p' ;;
	dnf) rpm -qa --qf '%{NAME}\n' "$1" ;;
	pacman)
		# Without the configuration, which may be readable by root only.
		pacman --config /dev/null -Qq 2>/dev/null | while read -r name; do
			# shellcheck disable=SC2254 # a pattern on purpose
			case $name in $1) echo "$name" ;; esac
		done
		;;
	esac
}

can_ask() { [ "$yes" = 0 ] && (: </dev/tty) 2>/dev/null; }

# The question $1; Enter and no terminal mean yes.
confirm() {
	can_ask || return 0
	printf '%s [Y/n] ' "$1" >/dev/tty
	read -r answer </dev/tty || return 1
	case $answer in '' | [Yy]*) return 0 ;; *) return 1 ;; esac
}

# How to become root: nothing for root itself, or a program that is allowed to do it now.
find_root() {
	root=''
	[ "$(id -u)" != 0 ] || return 0
	for root in sudo doas; do
		command -v "$root" >/dev/null 2>&1 || continue
		if "$root" -n true 2>/dev/null; then return 0; fi
		if (: </dev/tty) 2>/dev/null && "$root" true </dev/tty; then return 0; fi
	done
	return 1
}

# The package manager must not read the rest of this script from standard input.
as_root() { $root "$@" </dev/null; }

# rpm leaves packages half removed when its scripts cannot write temporary files, so nothing starts without room.
check_temporary() {
	probe=$(mktemp) || die "no temporary file can be made in ${TMPDIR:-/tmp}; nothing was changed"
	if head -c 4194304 /dev/zero >"$probe"; then
		rm -f "$probe"
	else
		rm -f "$probe"
		die "there is no space for temporary files in ${TMPDIR:-/tmp}; nothing was changed"
	fi
}

fetch() {
	if command -v curl >/dev/null 2>&1; then
		curl -fL --retry 3 --connect-timeout 30 --speed-limit 1024 --speed-time 30 ${3:+-sS} -o "$2" "$1"
	elif command -v wget >/dev/null 2>&1; then
		wget --tries=3 --timeout=30 ${3:+-q} -O "$2" "$1"
	else
		die "curl or wget is needed to download $1"
	fi || die "cannot download $1"
}

# URL FILE SHA256 [quiet]
fetch_checked() {
	fetch "$1" "$2" "${4:-}"
	sum=$(sha256sum "$2" | cut -d' ' -f1)
	[ "$sum" = "$3" ] || die "$1 has SHA-256 $sum instead of $3; it was not used"
}

# ------------------------------------------------------------------ the repositories

# The shell does not stop at an error inside a function that is called in a condition, with || or from
# clean_up. So every step here says itself what follows when it fails.
#
# The source and its key are files of one package, so they come, change and go together, and an update of the
# package brings a new address or a new key.

# The version of the installed package that adds the repository.
repository_version() {
	case $family in
	apt) dpkg-query -W -f '${db:Status-Status} ${Version}\n' "$REPOSITORY" 2>/dev/null | sed -n '/^not-installed \|^config-files /!s/^[^ ]* //p' ;;
	dnf) rpm -q --qf '%{VERSION}-%{RELEASE}\n' "$REPOSITORY" 2>/dev/null | grep -v ' ' ;;
	pacman) pacman --config /dev/null -Q "$REPOSITORY" 2>/dev/null | cut -d' ' -f2 ;;
	esac
}

# The packages dpkg has not finished with; $1 = own: those of Wallarium, other: all the rest.
unfinished() {
	dpkg-query -W -f '${db:Status-Status} ${db:Status-Eflag} ${Package}\n' 2>/dev/null |
		sed -n 's/^\(unpacked\|half-configured\|half-installed\) [^ ]* //p; s/^[^ ]* reinstreq //p' | sort -u |
		while read -r name; do
			case $name in
			wallarium | wallarium-web | wallarium-repository | wallarium-cef[0-9]*) whose=own ;;
			*) whose=other ;;
			esac
			[ "$whose" != "$1" ] || echo "$name"
		done
}

# apt does nothing while a package is unpacked and not configured. Those of Wallarium are finished here, and a file
# of theirs that the user changed stays. What to do with the files of other packages only the user can say.
finish_interrupted() {
	[ "$family" = apt ] || return 0
	own=$(unfinished own)
	if [ -n "$own" ]; then
		say "Finishing the interrupted installation of: $(echo "$own" | tr '\n' ' ')"
		# What is still wrong after it, the installation or the removal that follows puts right.
		# shellcheck disable=SC2086
		as_root env DEBIAN_FRONTEND=noninteractive dpkg --force-confdef --force-confold --configure $own || true
	fi
	other=$(unfinished other)
	if [ -n "$other" ] || [ -n "$(ls /var/lib/dpkg/updates 2>/dev/null)" ]; then
		say "The installation of other packages was interrupted${other:+: $(echo "$other" | tr '\n' ' ')}" >&2
		say "Run 'sudo dpkg --configure -a', and then this command again." >&2
		return 1
	fi
}

# A copy of this script that is older than the system knows neither its keys nor its address.
check_age() {
	now=$(repository_version) || now=''
	[ -z "$now" ] || [ "$now" = "$REPOSITORY_VERSION" ] ||
		[ "$(printf '%s\n' "$now" "$REPOSITORY_VERSION" | sort -V | tail -n 1)" = "$REPOSITORY_VERSION" ] ||
		die "this copy of the script is older than the installed Wallarium repository. Download it again: curl -fsSL $SITE/install.sh | sh"
}

pacman_install() {
	# Makes the key pacman signs trusted keys with, where there is none yet.
	as_root pacman-key --init || return 1
	# The files may be there without a record of them, after an installation that was killed.
	as_root pacman -U --noconfirm --overwrite '*wallarium*' "$1"
}

# Installs the package also over itself: that brings back whatever is missing or damaged.
add_repository() {
	case $family in
	apt) file=$REPOSITORY_DEB ;;
	dnf) file=$REPOSITORY_RPM ;;
	pacman) file=$REPOSITORY_PACMAN ;;
	esac
	fetch_checked "$PACKAGES/${file% *}" "$work/${file% *}" "${file#* }" quiet
	file=$work/${file% *}
	case $family in
	# It needs no other package, and apt refuses to work on one that is half installed.
	apt) as_root dpkg -i "$file" || return 1 ;;
	dnf)
		# No other repository is needed for it, and the one it replaces may be the broken one.
		action=install
		[ "$(repository_version)" != "$REPOSITORY_VERSION" ] || action=reinstall
		as_root dnf -y --disablerepo='*' "$action" "$file" || return 1
		# dnf stumbles once over what it kept from the time of another key.
		as_root rm -rf /var/cache/libdnf5/wallarium-* || return 1
		;;
	pacman)
		if ! pacman_install "$file"; then
			# pacman installs nothing while the database of a repository is signed with an unknown key, and
			# does not even start while the source is missing.
			[ -x "$PACMAN_INCLUDE" ] || return 1
			say "Trying again without the Wallarium repository in /etc/pacman.conf."
			as_root "$PACMAN_INCLUDE" remove && pacman_install "$file" || return 1
		fi
		;;
	esac
	# pacman does not stop when the script of a package fails, and the script gives it the key. The repository is
	# included after that.
	source_exists && key_trusted "$FINGERPRINT" || return 1
	[ "$family" != pacman ] || as_root "$PACMAN_INCLUDE" add
}

# Prints the names of the keys among the packages of rpm: "version-release", where the version is the end of the
# fingerprint or all of it.
rpm_keys() {
	keys=$(rpm -qa --qf '%{VERSION}-%{RELEASE}\n' 'gpg-pubkey*') || return 1
	for name in $keys; do
		for key in $ALL_KEYS; do
			case $key in *"$(printf '%s' "${name%-*}" | tr '[:lower:]' '[:upper:]')") echo "$name" ;; esac
		done
	done | sort -u
}

# The package manager trusts the key $1, or any key of the repository, as far as that can be seen without root: pacman.conf may be readable by
# root only, so pacman-key looks in the usual place.
key_trusted() {
	case $family in
	apt) [ -e "$APT_KEY" ] ;;
	dnf) [ -e "$RPM_KEY" ] || [ -n "$(rpm_keys)" ] ;;
	pacman)
		for key in ${1:-$ALL_KEYS}; do
			! pacman-key --config /dev/null --list-keys "$key" >/dev/null 2>&1 || return 0
		done
		return 1
		;;
	esac
}

# Ends the trust in the keys where it does not end with the package: rpm keeps the keys it was given, and the
# script of a package may have failed. Succeeds only when they are known to be gone.
remove_keys() {
	case $family in
	apt) [ ! -e "$APT_KEY" ] ;;
	dnf)
		keys=$(rpm_keys) || return 1
		for name in $keys; do
			as_root rpm -e "gpg-pubkey-$name" 2>/dev/null || as_root rpmkeys --delete "${name%-*}" || return 1
		done
		keys=$(rpm_keys) && [ -z "$keys" ]
		;;
	pacman)
		as_root sh -c '
			for key in "$@"; do
				pacman-key --list-keys "$key" >/dev/null 2>&1 || continue
				pacman-key --delete "$key" >/dev/null 2>&1
				! pacman-key --list-keys "$key" >/dev/null 2>&1 || exit 1
			done' sh $ALL_KEYS
		;;
	esac
}

remove_repository() {
	now=$(repository_version) || now=''
	[ ! -r "$KEYS" ] || ALL_KEYS="$ALL_KEYS $(cat "$KEYS")"
	case $family in
	apt)
		# In whatever state it is.
		! dpkg-query -W "$REPOSITORY" >/dev/null 2>&1 ||
			as_root dpkg --force-remove-reinstreq --purge "$REPOSITORY" || return 1
		# Without the package its source has no key.
		as_root rm -f "$APT_SOURCE" "$APT_SOURCE.dpkg-dist" "$APT_SOURCE.save" || return 1
		as_root rm -f /var/lib/apt/lists/*wallarium* || return 1
		;;
	dnf)
		[ -z "$now" ] || remove_packages "$REPOSITORY" || return 1
		as_root rm -f "$RPM_SOURCE" "$RPM_SOURCE.rpmsave" "$RPM_SOURCE.rpmnew" || return 1
		as_root rm -f "$RPM_KEY" "$RPM_KEY-2" || return 1
		as_root rm -rf /var/cache/libdnf5/wallarium-* || return 1
		;;
	pacman)
		# The line in pacman.conf goes first: pacman does not run at all when the source is missing.
		[ ! -x "$PACMAN_INCLUDE" ] || as_root "$PACMAN_INCLUDE" remove || return 1
		[ -z "$now" ] || remove_packages "$REPOSITORY" || return 1
		as_root sh -c '
			if grep -q "^[[:space:]]*Include[[:space:]]*=[[:space:]]*$1" /etc/pacman.conf; then
				echo "remove the line with $1 from /etc/pacman.conf first" >&2
				exit 1
			fi
			rm -f "$1"' sh "$PACMAN_SOURCE" || return 1
		as_root rm -f "$PACMAN_SOURCE.pacnew" "$PACMAN_SOURCE.pacsave" /var/lib/pacman/sync/wallarium.* || return 1
		;;
	esac
	! source_exists && remove_keys
}

# The file that names the repository.
source_exists() {
	case $family in
	apt) [ -e "$APT_SOURCE" ] ;;
	dnf) [ -e "$RPM_SOURCE" ] ;;
	pacman) [ -e "$PACMAN_SOURCE" ] ;;
	esac
}

repository_installed() { source_exists || [ -n "$(repository_version)" ]; }

# Something of the repository is there, even if only what an attempt that stopped half-way left.
repository_left() {
	repository_installed || key_trusted
}

# On a terminal the user answers about changed files of the other packages that come along.
apt_install() {
	if can_ask; then $root apt-get install -y "$@" </dev/tty
	else as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y "$@"; fi
}

dnf_run() {
	if can_ask; then $root dnf "$@" </dev/tty
	else as_root dnf -y "$@"; fi
}

install_packages() {
	case $family in
	apt)
		as_root env DEBIAN_FRONTEND=noninteractive apt-get update ||
			# Another source of this system may be the broken one.
			as_root apt-get update -o Dir::Etc::sourcelist="$APT_SOURCE" -o Dir::Etc::sourceparts=- \
				-o APT::Get::List-Cleanup=0 || return 1
		# shellcheck disable=SC2086 # package names
		apt_install $packages && return 0
		# Without a terminal nobody answered for a changed file, of Wallarium or of another package.
		[ -n "$(unfinished own)" ] && finish_interrupted && apt_install $packages
		;;
	dnf)
		# "install" leaves an installed package at its version.
		# On a terminal dnf asks itself: it may have to accept the key of another repository too.
		# shellcheck disable=SC2086
		dnf_run --refresh --setopt=wallarium.skip_if_unavailable=False install $packages &&
			dnf_run --setopt=wallarium.skip_if_unavailable=False upgrade $packages
		;;
	pacman)
		# Arch supports only complete updates. On a terminal pacman asks about them itself: it may offer
		# a choice, such as the Vulkan driver.
		if can_ask; then
			# shellcheck disable=SC2086
			$root pacman -Syu --needed --overwrite '*wallarium*' $packages </dev/tty
		else
			# shellcheck disable=SC2086
			as_root pacman -Syu --needed --noconfirm --overwrite '*wallarium*' $packages
		fi
		;;
	esac
}

# $1: package names
remove_packages() {
	# shellcheck disable=SC2086
	case $family in
	apt) as_root env DEBIAN_FRONTEND=noninteractive apt-get purge -y $1 ;;
	# Only these: dnf would also remove what it thinks nobody needs any more.
	dnf) as_root dnf -y --setopt=clean_requirements_on_remove=False remove $1 ;;
	pacman) as_root pacman -Rn --noconfirm $1 ;;
	esac
}

# ------------------------------------------------------------------ the copy in the home directory

fetch_uninstaller() {
	mkdir -p "$work/uninstall/share/installer"
	fetch_checked "$SITE/home/$VERSION/uninstall.sh" "$work/uninstall/uninstall.sh" "$UNINSTALL_SHA256" quiet
	fetch_checked "$SITE/home/$VERSION/leftovers.sh" "$work/uninstall/share/installer/leftovers.sh" "$LEFTOVERS_SHA256" quiet
}

# Settings and chosen wallpapers are not in the copy, and the packages use the same ones.
replace_home_copy() {
	was_running=0
	! systemctl --user is-active --quiet "$UNIT" 2>/dev/null || was_running=1
	niri=${XDG_CONFIG_HOME:-$HOME/.config}/niri/config.kdl
	tray=0
	! grep -qsF '// BEGIN wallarium tray' "$niri" || tray=1
	sh "$work/uninstall/uninstall.sh" </dev/null ||
		die "the packages are installed, but the copy in $HOME/.local/opt/wallarium could not be removed and is still the one in use. Run this command again."
	# An autostart entry may name a program of the copy by its path.
	for name in wallarium-session wallarium-tray wallarium-picker; do
		link=$HOME/.local/bin/$name
		{ [ ! -e "$link" ] && [ ! -L "$link" ]; } || continue
		if grep -rqsF "/.local/bin/$name" "${XDG_CONFIG_HOME:-$HOME/.config}"/niri \
			"${XDG_CONFIG_HOME:-$HOME/.config}"/hypr "${XDG_CONFIG_HOME:-$HOME/.config}"/sway \
			"${XDG_CONFIG_HOME:-$HOME/.config}"/labwc "${XDG_CONFIG_HOME:-$HOME/.config}"/autostart; then
			ln -s "/usr/bin/$name" "$link"
			say "$link now leads to /usr/bin/$name: your autostart uses that path"
		fi
	done
	if [ "$tray" = 1 ]; then
		say "The tray started from $niri with the copy. To start the packaged one at login, add this line there:"
		say '  spawn-at-startup "wallarium-tray" "--wait-for-host" "30"'
	fi
}

install_home() {
	for tool in tar zstd sha256sum python3; do
		command -v "$tool" >/dev/null 2>&1 || die "$tool is needed to install the archive; install it and run this command again"
	done
	# Links that replace_home_copy left for the packages.
	for name in wallarium-session wallarium-tray wallarium-picker; do
		if [ "$(readlink "$HOME/.local/bin/$name" 2>/dev/null)" = "/usr/bin/$name" ]; then rm "$HOME/.local/bin/$name"; fi
	done
	name=wallarium-$VERSION-x86_64-linux
	say "Downloading Wallarium $VERSION"
	fetch_checked "$ARCHIVES/v$VERSION/$name.tar.zst" "$work/$name.tar.zst" "$ARCHIVE_SHA256"
	tar --zstd -xf "$work/$name.tar.zst" -C "$work"
	set --
	[ "$web" = 1 ] || set -- --no-cef
	(cd "$work/$name" && ./install.sh "$@" </dev/null) || die "the installer of the archive stopped, see above"
	say ""
	say "Update: run the same command again. Remove: the same command with --remove."
}

# ------------------------------------------------------------------ the end of the installation

# A version without a settings file chose these wallpapers. It kept them in intent.json, which no later one reads.
must_choose_again() {
	settings=${XDG_CONFIG_HOME:-$HOME/.config}/wallarium/config.toml
	[ ! -e "$settings" ] && [ ! -L "$settings" ] &&
		grep -qs '"project"' "$HOME/.local/state/wallarium/intent.json"
}

# The service starts now in the user's desktop session, and not without one.
start_service() {
	[ "$(id -u)" != 0 ] && [ -n "${XDG_RUNTIME_DIR:-}" ] || return 1
	if ! /usr/bin/wallarium-session start </dev/null; then
		warn "the wallpaper service did not start; see: systemctl --user status $UNIT"
		return 0
	fi
	systemctl --user is-active --quiet "$UNIT"
}

finish_packages() {
	say ""
	say "Wallarium is installed. New versions come with the updates of your system."
	gnome=0
	case ":${XDG_CURRENT_DESKTOP:-}:" in *:GNOME:*) gnome=1 ;; esac
	if [ "$fresh" = 1 ] && [ "$gnome" = 1 ]; then
		say "GNOME shows wallpapers through an extension. Log out and in, then switch it on:"
		say "  gnome-extensions enable wallarium@wallarium.github.io"
		say "and start the wallpaper service: wallarium-session start"
	elif [ "$fresh" = 1 ] || [ "${was_running:-0}" = 1 ]; then
		start_service || say "Start the wallpaper service from your graphical session: wallarium-session start"
	fi
	if must_choose_again; then
		say "Choose your wallpapers and settings again: those of the version before are not carried over, and the"
		say "screen stays without wallpapers until then. Open Wallarium from the applications menu."
	elif [ "$fresh" = 1 ]; then
		say "Choose wallpapers in Wallarium from the applications menu."
	fi
	if [ "$fresh" = 1 ]; then
		say "To start it at login: $GUIDE#start-with-your-session"
	fi
}

# ------------------------------------------------------------------ what to do

# Also after an error or Ctrl-C.
clean_up() {
	# A repository added for an installation that failed would stand in the way of the system's own updates,
	# and its key would stay trusted.
	if [ "$undo" = 1 ] && { [ -n "$have" ] || [ -z "$(installed wallarium)" ]; }; then
		if remove_repository; then
			say "The repository and its key were removed again." >&2
		else
			warn "the repository or its key could not be removed, see above; run this command with --remove"
		fi
	fi
	[ -z "$work" ] || rm -rf "$work"
}

main() {
	web='' home=0 remove=0 yes=0 dry_run=0
	while [ $# -gt 0 ]; do
		case $1 in
		--web) web=1 ;;
		--no-web) web=0 ;;
		--home) home=1 ;;
		--remove) remove=1 ;;
		--yes | -y) yes=1 ;;
		--dry-run) dry_run=1 ;;
		-h | --help) usage; exit 0 ;;
		*) usage >&2; die "unknown option: $1" ;;
		esac
		shift
	done

	case ${HOME:-} in /?*) ;; *) die "HOME must be an absolute path" ;; esac
	data=${XDG_DATA_HOME:-$HOME/.local/share}
	copy=0
	[ ! -d "$HOME/.local/opt/wallarium/releases" ] || copy=1
	if [ "$(id -u)" = 0 ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
		owner_home=$(getent passwd "$SUDO_USER" | cut -d: -f6)
		[ ! -d "$owner_home/.local/opt/wallarium/releases" ] ||
			die "$SUDO_USER has a copy of Wallarium in the home directory. Run this command as $SUDO_USER, without sudo: it asks for root itself"
	fi

	work=''
	undo=0
	trap clean_up EXIT
	trap 'exit 130' INT
	trap 'exit 143' TERM

	family=$(find_family)
	have='' have_web=''
	if [ -n "$family" ]; then
		have=$(installed wallarium; installed wallarium-bin; installed wallarium-git)
		have_web=$(installed wallarium-web; installed 'wallarium-cef*')
	fi

	if [ "$remove" = 1 ]; then remove_all; return; fi
	check_machine

	where=packages reason=''
	if [ "$home" = 1 ]; then
		where=home
	elif [ -z "$family" ]; then
		where=home reason="There are no Wallarium packages for this system."
	fi

	if [ "$where" = packages ]; then
		check_age
		case $have in *wallarium-git*) die "wallarium-git is installed. Remove it first to change to the packages: sudo pacman -R wallarium-git" ;; esac
	fi
	fresh=1
	if [ -n "$have" ] || [ "$copy" = 1 ]; then fresh=0; fi
	if [ -z "$web" ]; then
		if [ -n "$have_web" ]; then
			web=1
		elif [ "$copy" = 1 ]; then
			web=0
			for runtime in "$data"/wallarium/runtime/cef[0-9]*; do [ ! -d "$runtime" ] || web=1; done
		elif [ -n "$have" ]; then
			web=0
		else
			size=120
			[ "$where" = packages ] || size=340
			web=1
			[ "$dry_run" = 1 ] || confirm "Web wallpapers need a browser runtime, $size MB more to download. Install it?" || web=0
		fi
	fi

	[ "$where" = packages ] || check_home
	show_plan
	[ "$dry_run" = 0 ] || return 0
	confirm "Continue?" || die "nothing was changed"
	if [ "$where" = packages ] && ! find_root; then
		where=home reason="The packages need root, and neither sudo nor doas gave it."
		check_home
		show_plan
		confirm "Continue?" || die "nothing was changed"
	fi

	if [ "$where" = home ]; then
		# On the disk of the home directory: /tmp may be too small.
		mkdir -p "$HOME/.cache"
		work=$(mktemp -d "$HOME/.cache/wallarium-install.XXXXXX")
		install_home
		return
	fi

	check_temporary
	work=$(mktemp -d)
	[ "$copy" = 0 ] || fetch_uninstaller
	finish_interrupted || die "nothing was changed"
	repository_installed || undo=1
	add_repository || die "the repository could not be added, see above"
	install_packages || die "the packages were not installed or updated, see above"
	undo=0
	# Packages of another origin may have been replaced under new names.
	have_web=$(installed wallarium-web; installed 'wallarium-cef*')
	if [ "$web" = 0 ] && [ -n "$have_web" ]; then remove_packages "$have_web"; fi
	[ "$copy" = 0 ] || replace_home_copy
	finish_packages
}

# The archive belongs to one user, and its copy would take the place of installed packages.
check_home() {
	[ -z "$have" ] ||
		die "${reason:+$reason }The package $(echo "$have" | head -n1) is installed. Update it with the package manager, or remove it before installing into the home directory"
	[ "$(id -u)" != 0 ] ||
		die "${reason:+$reason }Run this command as the user who will see the wallpapers: the archive is installed into the home directory"
}

show_plan() {
	[ -z "$reason" ] || say "$reason"
	runtime="with web wallpapers"
	[ "$web" = 1 ] || runtime="without web wallpapers"
	if [ "$where" = home ]; then
		say "Wallarium $VERSION will be installed into your home directory, $runtime:"
		say "  - download the release archive from GitHub and check its SHA-256"
		say "  - run its installer: ~/.local/opt/wallarium, ~/.local/bin, a systemd user service; no root"
		say "  - updates do not come by themselves: run the same command again"
		return
	fi
	packages=wallarium
	[ "$web" = 0 ] || packages="wallarium wallarium-web"
	say "Wallarium will be installed from its package repository, $runtime. As root:"
	say "  - install $REPOSITORY, which adds the signed repository $SITE"
	say "    and its key $FINGERPRINT"
	case $family in
	apt) say "  - apt-get update, then apt-get install $packages" ;;
	dnf) say "  - dnf install $packages" ;;
	pacman)
		say "  - add the line 'Include = $PACMAN_SOURCE' to /etc/pacman.conf"
		say "  - pacman -Syu $packages: this also updates the rest of the system"
		;;
	esac
	if [ "$web" = 0 ] && [ -n "$have_web" ]; then say "  - remove $(echo "$have_web" | tr '\n' ' ')"; fi
	if [ "$copy" = 1 ]; then
		say "Then, without root:"
		if must_choose_again; then
			say "  - remove the copy of Wallarium from your home directory (~/.local/opt/wallarium). You will have to"
			say "    choose your wallpapers and settings again. To keep that way of installing, run this command with --home"
		else
			say "  - remove the copy of Wallarium from your home directory (~/.local/opt/wallarium); settings and"
			say "    chosen wallpapers stay. To keep using that copy instead, run this command with --home"
		fi
	fi
}

remove_all() {
	names=$(printf '%s\n%s\n' "$have_web" "$have" | sed '/^$/d' | sort -u | tr '\n' ' ')
	repository=0
	! { [ -n "$family" ] && repository_left; } || repository=1
	if [ -z "$names" ] && [ "$repository$copy" = 00 ]; then say "Wallarium is not installed."; return; fi
	say "Wallarium will be removed; settings and chosen wallpapers stay:"
	[ -z "$names" ] || say "  - as root: remove the packages $names"
	[ "$repository" = 0 ] || say "  - as root: remove the repository and its key"
	[ "$copy" = 0 ] || say "  - remove the copy in the home directory (~/.local/opt/wallarium)"
	[ "$dry_run" = 0 ] || return 0
	confirm "Continue?" || die "nothing was changed"
	check_temporary
	if [ "$copy" = 1 ]; then
		work=$(mktemp -d)
		fetch_uninstaller
	fi
	if [ -n "$names" ] || [ "$repository" = 1 ]; then
		find_root || die "removing the packages needs root"
		finish_interrupted || die "nothing was removed"
		[ -z "$names" ] || remove_packages "$names"
		if [ "$repository" = 1 ]; then
			remove_repository || die "the repository or its key could not be removed, see above"
		fi
	fi
	[ "$copy" = 0 ] || sh "$work/uninstall/uninstall.sh" </dev/null
	say "Wallarium is removed. To remove its settings too: rm -r ~/.config/wallarium ~/.local/state/wallarium"
}

main "$@"
exit 0
}
