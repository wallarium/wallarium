# build.sh defines stage, pkg_version, pkg_release, cef and cef_version.
%global _build_id_links none
%global _buildhost localhost
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1

Name: wallarium-web
Version: %{pkg_version}
Release: %{pkg_release}
Summary: Web wallpapers for Wallarium
License: GPL-3.0-or-later
URL: https://github.com/wallarium/wallarium
ExclusiveArch: x86_64
Requires: wallarium = %{version}-%{release}
Requires: %{cef} >= %{cef_version}

%description
This package has no files of its own. It brings the browser runtime that the
installed version of Wallarium works with, and updates bring the right one when a
new version needs another.

%files
