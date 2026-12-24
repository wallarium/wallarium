# Packs the tree that stage.sh laid out; build.sh defines stage, pkg_version and pkg_release.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
%global _buildhost localhost
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1
%global _binary_payload w19.zstdio

Name: wallarium
Version: %{pkg_version}
Release: %{pkg_release}
Summary: Live wallpaper engine for Wayland desktops
License: GPL-3.0-or-later
URL: https://github.com/wallarium/wallarium
ExclusiveArch: x86_64
# Run as programs; by path, because ffmpeg-free of Fedora and ffmpeg of RPM Fusion both have them.
Requires: /usr/bin/ffmpeg
Requires: /usr/bin/ffprobe
Requires: systemd
# setpriv, for running-services.
Requires: util-linux
# Loaded at run time, so rpm does not see them.
Requires: libglvnd-egl
Requires: libglvnd-glx
Requires: libwayland-client
Requires: libwayland-egl
Requires: libX11
Requires: libX11-xcb
Requires: libXcursor
Requires: libXi
Requires: libXrender
Requires: libxkbcommon
Requires: libxkbcommon-x11
Requires: vulkan-loader
Recommends: mesa-vulkan-drivers
Recommends: pulseaudio-daemon
Suggests: wallarium-web

%description
Wallarium plays the scene, video and web wallpapers of a Wallpaper Engine
library from Steam as the desktop background. It has a wallpaper picker, a tray
icon and a systemd user service.

The package starts nothing by itself, with one exception: a Cinnamon, MATE or
XFCE session on X11 starts the service at the next login, through
/etc/xdg/autostart/wallarium.desktop.

An update restarts the service where it is running. Web wallpapers need the
wallarium-web package.

# After the whole transaction, so that an update of the browser runtime restarts the service too.
%transfiletriggerin -- /usr/lib/wallarium
/usr/lib/wallarium/running-services restart || :

%preun
if [ "$1" = 0 ]; then /usr/lib/wallarium/running-services stop || :; fi

%install
mkdir -p %{buildroot}
cp -a %{stage}/. %{buildroot}

%files
%license /usr/share/licenses/wallarium
# Whoever switched the autostart off here does not want it back: the new version goes to .rpmnew.
%config(noreplace) /etc/xdg/autostart/wallarium.desktop
/usr/bin/wallarium
/usr/bin/wallarium-picker
/usr/bin/wallarium-session
/usr/bin/wallarium-tray
/usr/lib/systemd/user/wallarium.service
# GNOME Shell is not required, so the package owns the directories too.
%dir /usr/share/gnome-shell
%dir /usr/share/gnome-shell/extensions
/usr/share/gnome-shell/extensions/wallarium@wallarium.github.io
/usr/lib/wallarium
/usr/share/applications/wallarium-picker.desktop
/usr/share/applications/wallarium-tray.desktop
/usr/share/icons/hicolor/*/apps/wallarium.*
# Plasma is not required, so the package owns the directories too.
%dir /usr/share/plasma
%dir /usr/share/plasma/wallpapers
/usr/share/plasma/wallpapers/io.github.wallarium
/usr/share/wallarium
