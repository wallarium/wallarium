# Packs the tree that stage.sh laid out; build.sh defines stage, pkg_version and pkg_release.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
%global _buildhost localhost
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1
%global _binary_payload w19.zstdio
# Private libraries: no other package may resolve against them.
%global __provides_exclude_from ^/usr/lib/wallarium/

Name: wallarium-cef158
Version: %{pkg_version}
Release: %{pkg_release}
Summary: Browser runtime for the web wallpapers of Wallarium
# CEF itself is BSD-3-Clause; Chromium and the libraries built into it have their own licences,
# listed with their texts in CREDITS.html.
License: BSD-3-Clause AND LicenseRef-Chromium-Credits
URL: https://cef-builds.spotifycdn.com/index.html
ExclusiveArch: x86_64
Enhances: wallarium
# The sandbox the engine starts the browser in.
Requires: /usr/bin/bwrap

%description
The official build of the Chromium Embedded Framework 158, the exact version
Wallarium is made for. It lives in the private directory of Wallarium and is of
no use to other programs.

The files come from %{cef_source}
without Chromium's setuid sandbox helper, which Wallarium does not use, and with
the debug symbols removed from the libraries. The licences of Chromium and of the
libraries built into it are in CREDITS.html.

%install
mkdir -p %{buildroot}
cp -a %{stage}/. %{buildroot}

%files
%license /usr/share/licenses/wallarium-cef158
%dir /usr/lib/wallarium
/usr/lib/wallarium/cef158
