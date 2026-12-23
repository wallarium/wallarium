#!/bin/bash
# prepare.sh [FEDORA_MIRROR]: installs the programs session.sh needs, in Containerfile.
set -eu
export DEBIAN_FRONTEND=noninteractive
if command -v apt-get >/dev/null; then
	apt-get update -q
	apt-get install -y -q --no-install-recommends ca-certificates curl sudo systemd systemd-sysv dbus-user-session libpam-systemd \
		python3 zstd ffmpeg libvulkan1 libpulse0 libegl1 libfontconfig1 util-linux
elif command -v dnf >/dev/null; then
	if [ -n "${1:-}" ]; then
		sed -i 's|^enabled=1|enabled=0|' /etc/yum.repos.d/fedora-cisco*.repo
		sed -i -e 's|^metalink=|#&|' -e "s|^#baseurl=http://download.example/pub/fedora/linux|baseurl=$1|" \
			/etc/yum.repos.d/fedora{,-updates}.repo
	fi
	dnf -y install sudo systemd util-linux python3 zstd tar ffmpeg-free vulkan-loader pulseaudio-libs libglvnd-egl fontconfig
else
	pacman -Syu --noconfirm --needed sudo python zstd ffmpeg vulkan-icd-loader vulkan-swrast libpulse libglvnd fontconfig
	# In a container dbus-broker has no audit log to start with, and systemd-userdbd finds no users.
	systemctl mask systemd-userdbd.socket systemd-userdbd.service systemd-homed.service
	pacman -Rdd --noconfirm dbus-broker-units
	pacman -S --noconfirm dbus-daemon-units
fi
# The user of session.sh; systemd starts its manager at boot.
useradd -m user
mkdir -p /etc/sudoers.d /var/lib/systemd/linger
echo 'user ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/check
touch /var/lib/systemd/linger/user
