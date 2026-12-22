#!/usr/bin/python3
"""Write the licence texts of the Rust code compiled into the Linux binaries:

    crate_licenses.py OUT_DIR
        Rust-crates.txt             every licence file of the linked crates, bundled C code included
        Rust-standard-library.html  the notices of the standard library, from the toolchain

The crates are the normal dependencies `cargo tree` selects for x86_64 Linux; build tools, tests and
procedural macros are not in the binaries. A crate that ships no licence of its own gets the text of a
crate from the same repository, or else the toolchain's copy of the licence it names. Code that a crate
took from elsewhere without the notice is covered by NOTICES. The output depends only on Cargo.lock and the toolchain.
packaging/linux/build-archive.sh runs this in the build container. Cargo may download crates that the
build did not need: `cargo metadata` reads the unused optional ones too.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

TARGET = "x86_64-unknown-linux-gnu"
LICENSE_FILE = re.compile(r"(licen[cs]e|copying|copyright|notice|unlicense)", re.I)
RULE = "=" * 80
# The name of a licence file in a source comment, but not in a URL.
REFERENCE = re.compile(r"(?<![\w./-])((?:LICEN[CS]E|COPYING|UNLICENSE)[.-][A-Za-z0-9][\w.-]*)")
SOURCES = (".rs", ".c", ".h")
# Licences of code inside a crate whose text the crate leaves out: files of tools/crate_notices.
# The version is part of the key, so an update of the crate stops the build until this is reviewed.
CHROMIUM = ("AccessKit/LICENSE.chromium", "parts derived from Chromium, https://github.com/AccessKit/accesskit")
NOTICES = {
    ("accesskit", "0.25.2"): CHROMIUM,
    ("accesskit_atspi_common", "0.21.1"): CHROMIUM,
    ("accesskit_consumer", "0.39.2"): CHROMIUM,
    ("icu_provider", "2.4.0"): ("rustc-hash/LICENSE-MIT", "fxhash_32 in src/marker.rs, adapted from "
                                "https://github.com/rust-lang/rustc-hash, Copyright 2015 The Rust Project Developers"),
    ("i-slint-core", "1.19.0"): ("Flutter/LICENSE", "scroll physics ported from https://github.com/flutter/flutter"),
    ("resvg", "0.49.0"): ("gaussianiir/LICENSE", "src/filter/iir_blur.rs, based on gaussianiir by Pascal Getreuer"),
}


def fail(message):
    raise SystemExit(f"crate_licenses: {message}")


def linked_crates(tree, packages, members):
    """The packages among the `NAME vVERSION` lines of cargo tree that are not ours, in order."""
    linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    chosen = [package for package in packages
              if package["id"] not in members and (package["name"], "v" + package["version"]) in linked]
    return sorted(chosen, key=lambda package: (package["name"], package["version"]))


def license_files(package):
    root = Path(package["manifest_path"]).parent
    names = {path.relative_to(root).as_posix() for path in root.rglob("*")
             if path.is_file() and LICENSE_FILE.match(path.name)}
    if package["license_file"]:
        names.add(package["license_file"])
    return [(name, (root / name).read_text("utf-8", errors="replace").strip()) for name in sorted(names)]


def has_own_license(package, files):
    """Whether a text covers the crate itself, not only code bundled deeper in it."""
    return any(name == package["license_file"] or re.fullmatch(r"(LICENSES/)?[^/]+", name) for name, _ in files)


def repository(package):
    found = re.match(r"https?://[^/]+/[^/]+/[^/]+", package["repository"] or "")
    return found and found.group().removesuffix(".git")


def borrowed_license(package, packages, texts):
    """(description, text) of the licence a crate names but does not carry."""
    for other in packages:
        if repository(package) and (repository(other), other["license"]) == (repository(package), package["license"]):
            for name, text in license_files(other):
                if "/" not in name:
                    return f"{name} of {other['name']}, from the same repository", text
    # The first choice of the licence expression that is known.
    for name in re.split(r"\s+OR\s+|/", package["license"] or ""):
        path = texts / f"{name.strip()}.txt"
        if path.is_file():
            authors = ", ".join(re.sub(r"\s*<[^>]*>", "", author) for author in package["authors"]) or "its authors"
            return f"{name.strip()} applies; copyright {authors}", path.read_text("utf-8").strip()
    return fail(f"{package['name']} {package['version']} ({package['license']}) has no licence text")


def check_references(package, names):
    """Stop when a source names a licence file that is not among the names of the collected texts."""
    known = {Path(name).name for name in names}
    # Under "MIT or Apache" either text is enough, and the licence of the crate itself is always there.
    either = {"LICENSE-MIT", "LICENSE-APACHE"}
    if known & either or re.search("MIT|Apache", package["license"] or ""):
        known |= either
    root = Path(package["manifest_path"]).parent
    for path in sorted(root.rglob("*")):
        if path.suffix in SOURCES and path.is_file():
            for name in REFERENCE.findall(path.read_text("utf-8", errors="replace")):
                if name.rstrip(".-") not in known:
                    fail(f"{package['name']} {package['version']}: {path.relative_to(root)} refers to "
                         f"{name.rstrip('.-')}, which the crate does not contain; add it to NOTICES")


def render(packages, texts, notices, notice_dir):
    # Each text once, with everything it applies to.
    applies = {}
    unused = set(notices)
    for package in packages:
        title = f"{package['name']} {package['version']} ({package['license'] or 'see the text'})"
        files = license_files(package)
        names = [name for name, _ in files]
        for name, text in files:
            applies.setdefault(text, []).append(f"{title}: {name}")
        if not has_own_license(package, files):
            description, text = borrowed_license(package, packages, texts)
            applies.setdefault(text, []).append(f"{title}: no text in the crate, {description}")
        key = (package["name"], package["version"])
        if key in notices:
            unused.discard(key)
            name, what = notices[key]
            names.append(name)
            applies.setdefault((notice_dir / name).read_text("utf-8").strip(), []).append(f"{title}: {what}")
        check_references(package, names)
    if unused:
        fail(f"NOTICES names crates that are not linked: {sorted(unused)}; review them after an update")
    parts = ["Licences of the Rust crates compiled into the Wallarium binaries.\n"
             "Each text follows the list of the crates and files it comes from."]
    parts += ["\n".join([RULE, *owners, RULE, "", text]) for text, owners in applies.items()]
    return "\n\n".join(parts) + "\n"


def run(*command):
    done = subprocess.run(command, capture_output=True, text=True, check=False)
    return done.stdout if done.returncode == 0 else fail(f"{command[0]}: {done.stderr.strip()[-400:]}")


def main():
    if len(sys.argv) != 2:
        fail("usage: crate_licenses.py OUT_DIR")
    out = Path(sys.argv[1]).resolve()
    tools = Path(__file__).resolve().parent
    os.chdir(tools.parent)
    tree = run("cargo", "tree", "--locked", "--workspace", "--target", TARGET, "--edges", "normal,no-proc-macro",
               "--prefix", "none", "--no-dedupe", "--format", "{p}")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET))
    documentation = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    out.mkdir(parents=True, exist_ok=True)
    crates = linked_crates(tree, metadata["packages"], metadata["workspace_members"])
    text = render(crates, documentation / "licenses", NOTICES, tools / "crate_notices")
    (out / "Rust-crates.txt").write_text(text, "utf-8")
    shutil.copyfile(documentation / "COPYRIGHT-library.html", out / "Rust-standard-library.html")


if __name__ == "__main__":
    main()
