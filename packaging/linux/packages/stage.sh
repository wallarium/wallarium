#!/bin/bash
# Lay out one package as its AUR recipe does:
#   stage.sh PKGBUILD_DIR SRCDIR DESTDIR NAME
# The recipe's prepare() and package() are the only description of the system layout and of the
# launcher and unit substitutions; the deb and the rpm take their files from here. NAME replaces
# pkgname (it names the licence directory). SRCDIR holds the unpacked source of the recipe.
# shellcheck disable=SC2034 # the recipe reads the variables set here
set -euo pipefail
umask 022

recipe=$(realpath "$1") srcdir=$(realpath "$2") name=$4
mkdir -p "$3"
pkgdir=$(realpath "$3")
prepare() { :; }
# shellcheck source=/dev/null
. "$recipe/PKGBUILD"
pkgname=$name
startdir=$recipe
cd "$srcdir"
prepare
cd "$srcdir"
package
