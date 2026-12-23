#!/bin/bash
# The package wallarium-repository in three formats: the address of the repository and the keys it may be signed
# with. build_site.py runs it in the packaging container:
#   build_package.sh CONFIGURATION KEYRING_HOME OUT FINGERPRINT...
# KEYRING_HOME is a GnuPG home with the public keys; the first fingerprint is the key that signs.
# shellcheck disable=SC2034 # formats.sh reads the variables set here
set -euo pipefail
umask 022

# shellcheck source=packaging/repository/repository.conf
. "$1"
keyring=$2 out=$3
shift 3
trusted=("$@")
here=/src/packaging/linux/packages
work=/tmp/wallarium-repository release=1 cef='' cef_version='' cef_source=''
# Not the time of the publication: the same contents give the same files.
export SOURCE_DATE_EPOCH=1767225600
rm -rf "$work"
mkdir "$work"
trap 'rm -rf "$work"' EXIT
# shellcheck source=packaging/linux/packages/formats.sh
. "$here/formats.sh"

gpg() { command gpg --homedir "$keyring" --batch --quiet "$@"; }
note='# Wallarium, live wallpapers: https://github.com/wallarium/wallarium
# From the package wallarium-repository.'

# FILE: writes standard input there.
file() { mkdir -p "$(dirname "$1")"; cat >"$1"; chmod 0644 "$1"; }

# STAGE: writes down all keys of the repository, for the one who removes it.
all_keys() { printf '%s\n' "${trusted[@]}" $RETIRED_KEYS | file "$1/usr/share/wallarium-repository/keys"; }

# The scripts of the package put the source into /etc/apt/sources.list.d.
gpg --armor --export "${trusted[@]}" | file "$work/apt/usr/share/keyrings/wallarium.asc"
file "$work/apt/usr/share/wallarium-repository/wallarium.sources" <<EOF
$note
Types: deb
URIs: $APT_URI
Suites: stable
Components: main
Architectures: amd64
Signed-By: /usr/share/keyrings/wallarium.asc
EOF
all_keys "$work/apt"
make_deb wallarium-repository "$work/apt" "$REPOSITORY_VERSION"

# A file for each key: from a file with two, of which it has one, dnf does not take the other. Always two files, the
# same one twice when there is one key: so a source that the user changed names the next key too.
[ ${#trusted[@]} -le 2 ] || { echo "more than two trusted keys" >&2; exit 1; }
rpm_key=/etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium
gpg --armor --export "${trusted[0]}" | file "$work/dnf$rpm_key"
gpg --armor --export "${trusted[1]:-${trusted[0]}}" | file "$work/dnf$rpm_key-2"
file "$work/dnf/etc/yum.repos.d/wallarium.repo" <<EOF
$note
[wallarium]
name=Wallarium
$RPM_SOURCE
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=file://$rpm_key file://$rpm_key-2
metadata_expire=6h
skip_if_unavailable=1
EOF
all_keys "$work/dnf"
make_rpm wallarium-repository "$work/dnf" "$REPOSITORY_VERSION"

{
	printf '%s\n[wallarium]\nSigLevel = %s\nServer = %s\n' "$note" "$PACMAN_SIGLEVEL" "$PACMAN_SERVER"
	[ -z "$PACMAN_CACHE_SERVER" ] || printf 'CacheServer = %s\n' "$PACMAN_CACHE_SERVER"
} | file "$work/pacman-stage/etc/pacman.d/wallarium.conf"
install -Dm0755 /src/packaging/repository/pacman-include.sh "$work/pacman-stage/usr/share/libalpm/scripts/wallarium-repository"
file "$work/pacman-stage/usr/share/libalpm/hooks/wallarium-repository.hook" <<'EOF'
[Trigger]
Operation = Remove
Type = Package
Target = wallarium-repository

[Action]
Description = Removing the Wallarium repository from pacman.conf...
When = PreTransaction
Exec = /usr/share/libalpm/scripts/wallarium-repository remove
AbortOnFail
EOF
all_keys "$work/pacman-stage"
keys=$work/pacman-stage/usr/share/pacman/keyrings
gpg --export "${trusted[@]}" | file "$keys/wallarium.gpg"
for key in "${trusted[@]}"; do echo "$key:4:"; done | file "$keys/wallarium-trusted"
# The keys go after the files: there is no moment with the source and without its key.
file "$work/pacman-stage.install" <<EOF
post_install() { pacman-key --populate wallarium; }
post_upgrade() {
	pacman-key --populate wallarium
	_delete $RETIRED_KEYS
}
post_remove() { _delete ${trusted[*]} $RETIRED_KEYS; }
_delete() {
	local key
	for key in "\$@"; do
		! pacman-key --list-keys "\$key" >/dev/null 2>&1 || pacman-key --delete "\$key" >/dev/null 2>&1
	done
}
EOF
make_pacman wallarium-repository "$work/pacman-stage" "$REPOSITORY_VERSION" <<'EOF'
pkgdesc='Package repository of Wallarium: address and key'
license=(GPL-3.0-or-later)
depends=(pacman)
backup=(etc/pacman.d/wallarium.conf)
install=wallarium-repository.install
EOF
