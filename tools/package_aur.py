#!/usr/bin/python3
"""Point packaging/aur/wallarium-bin at a release archive: its version and SHA-256."""

import argparse
import hashlib
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import package as pkg  # noqa: E402
from package import PackageError, require  # noqa: E402

DEFAULT_PKGDIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                              "packaging/aur/wallarium-bin")
ARCHIVE = re.compile(r"wallarium-([0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9.]+)?)-x86_64-linux\.tar\.zst")
HEX = re.compile(r"[0-9a-f]{64}")
SOURCE = "https://github.com/wallarium/wallarium/releases/download/v{version}/wallarium-{version}-x86_64-linux.tar.zst"


def archive_facts(archive):
    """(version, sha256) of the archive; its .sha256 file must agree with its contents."""
    name = os.path.basename(archive)
    match = ARCHIVE.fullmatch(name)
    require(match is not None, f"not a release archive name: {name}")
    version = match.group(1)
    require("-" not in version, f"pacman versions cannot contain '-': {version}")
    data, _ = pkg.read_small(archive + ".sha256", 4096, "archive .sha256")
    fields = data.decode("ascii", errors="replace").split()
    require(len(fields) == 2 and HEX.fullmatch(fields[0]) is not None and fields[1] == name,
            f"{archive}.sha256 must hold one line '<sha256>  {name}'")
    actual = pkg.file_digest(archive, "release archive")
    require(actual == fields[0], f"{archive}: SHA-256 {actual} differs from its .sha256 ({fields[0]})")
    return version, actual


def replace_once(text, pattern, line, label):
    found = re.findall(pattern, text, re.M)
    require(len(found) == 1, f"{label}: expected one line matching {pattern!r}, found {len(found)}")
    return re.sub(pattern, lambda _: line, text, count=1, flags=re.M)


def update(archive, pkgdir=DEFAULT_PKGDIR):
    archive, pkgdir = pkg.absolute(os.path.abspath(archive)), pkg.absolute(os.path.abspath(pkgdir))
    version, digest = archive_facts(archive)
    pkgbuild_path, srcinfo_path = pkgdir + "/PKGBUILD", pkgdir + "/.SRCINFO"
    pkgbuild = pkg.read_small(pkgbuild_path, 1 << 20, "PKGBUILD")[0].decode("utf-8")
    srcinfo = pkg.read_small(srcinfo_path, 1 << 20, ".SRCINFO")[0].decode("utf-8")
    old_version = re.search(r"^pkgver=(\S+)$", pkgbuild, re.M)
    rel = re.search(r"^pkgrel=([0-9]+)$", pkgbuild, re.M)
    require(old_version is not None and rel is not None, "PKGBUILD: no pkgver= or pkgrel= line")
    pkgrel = "1" if old_version.group(1) != version else rel.group(1)

    pkgbuild = replace_once(pkgbuild, r"^pkgver=.*$", f"pkgver={version}", "PKGBUILD")
    pkgbuild = replace_once(pkgbuild, r"^pkgrel=.*$", f"pkgrel={pkgrel}", "PKGBUILD")
    pkgbuild = replace_once(pkgbuild, r"^_archive_sha256=.*$", f"_archive_sha256='{digest}'", "PKGBUILD")
    name = f"wallarium-{version}-x86_64-linux.tar.zst"
    srcinfo = replace_once(srcinfo, r"^\tpkgver = .*$", f"\tpkgver = {version}", ".SRCINFO")
    srcinfo = replace_once(srcinfo, r"^\tpkgrel = .*$", f"\tpkgrel = {pkgrel}", ".SRCINFO")
    srcinfo = replace_once(srcinfo, r"^\tsource = .*$", f"\tsource = {name}::{SOURCE.format(version=version)}",
                           ".SRCINFO")
    srcinfo = replace_once(srcinfo, r"^\tsha256sums = .*$", f"\tsha256sums = {digest}", ".SRCINFO")
    pkg.atomic_write(pkgbuild_path, pkgbuild.encode(), 0o644)
    pkg.atomic_write(srcinfo_path, srcinfo.encode(), 0o644)
    return {"status": "updated", "pkgdir": pkgdir, "pkgver": version, "pkgrel": int(pkgrel), "sha256": digest}


def add_parser(commands):
    description = "write the version and SHA-256 of a release archive into packaging/aur/wallarium-bin"
    child = commands.add_parser("aur-bin-update", help=description, description=description)
    child.add_argument("--archive", required=True, help="wallarium-<version>-x86_64-linux.tar.zst with its .sha256")
    child.add_argument("--pkgdir", default=DEFAULT_PKGDIR, help="default packaging/aur/wallarium-bin")


def run(args):
    try:
        result = update(args.archive, args.pkgdir)
    except (PackageError, OSError, UnicodeError) as error:
        print(f"package: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    add_parser(parser.add_subparsers(dest="command", required=True))
    return run(parser.parse_args(argv))


if __name__ == "__main__":
    sys.exit(main())
