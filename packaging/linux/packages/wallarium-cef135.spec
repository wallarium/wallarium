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

Name: wallarium-cef135
Version: %{pkg_version}
Release: %{pkg_release}
Summary: Browser runtime for the web wallpapers of Wallarium
License: BSD-3-Clause
URL: https://cef-builds.spotifycdn.com/index.html
ExclusiveArch: x86_64
Enhances: wallarium
# The sandbox the engine starts the browser in.
Requires: /usr/bin/bwrap

%description
The official build of the Chromium Embedded Framework 135, the exact version
Wallarium is made for. It lives in the private directory of Wallarium and is of
no use to other programs.

%install
mkdir -p %{buildroot}
cp -a %{stage}/. %{buildroot}

%files
%license /usr/share/licenses/wallarium-cef135
%dir /usr/lib/wallarium
/usr/lib/wallarium/cef135
