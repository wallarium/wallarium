# packaging/repository/build_package.sh defines stage, pkg_version and pkg_release.
%global _build_id_links none
%global _buildhost localhost
%global use_source_date_epoch_as_buildtime 1
%global clamp_mtime_to_source_date_epoch 1

Name: wallarium-repository
Version: %{pkg_version}
Release: %{pkg_release}
Summary: Package repository of Wallarium
License: GPL-3.0-or-later
URL: https://github.com/wallarium/wallarium
ExclusiveArch: x86_64

%description
The address of the Wallarium repository for dnf and the key it is signed with. A
new address or a new key arrives as an update of this package.

%install
mkdir -p %{buildroot}
cp -a %{stage}/. %{buildroot}

%files
%config(noreplace) /etc/yum.repos.d/wallarium.repo
/etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium*
/usr/share/wallarium-repository
