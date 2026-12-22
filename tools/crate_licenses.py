#!/usr/bin/python3
"""Write the licence texts of the Rust code compiled into the Linux binaries:

    crate_licenses.py OUT_DIR
        Rust-crates.txt             every licence file of the linked crates, bundled C code included
        Rust-standard-library.html  the notices of the standard library, from the toolchain

The crates are the normal dependencies `cargo tree` selects for x86_64 Linux; build tools, tests and
procedural macros are not in the binaries. For a crate that ships no text the toolchain's copy of its
licence is used. The output depends only on Cargo.lock and the toolchain.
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


def fail(message):
    raise SystemExit(f"crate_licenses: {message}")


def linked_crates(tree, packages):
    """The external packages among the `NAME vVERSION` lines of cargo tree, in order."""
    linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    chosen = [package for package in packages
              if package["source"] and (package["name"], "v" + package["version"]) in linked]
    return sorted(chosen, key=lambda package: (package["name"], package["version"]))


def license_files(package):
    root = Path(package["manifest_path"]).parent
    names = {path.relative_to(root).as_posix() for path in root.rglob("*")
             if path.is_file() and LICENSE_FILE.match(path.name)}
    if package["license_file"]:
        names.add(package["license_file"])
    return [(name, (root / name).read_text("utf-8", errors="replace").strip()) for name in sorted(names)]


def standard_text(package, texts):
    """The text of a licence that the crate names but does not carry; its first choice that is known."""
    for name in re.split(r"\s+OR\s+|/", package["license"] or ""):
        path = texts / f"{name.strip()}.txt"
        if path.is_file():
            return name.strip(), path.read_text("utf-8").strip()
    return fail(f"{package['name']} {package['version']} ({package['license']}) has no licence text")


def render(packages, texts):
    # Each text once, with everything it applies to.
    applies = {}
    for package in packages:
        title = f"{package['name']} {package['version']} ({package['license'] or 'see the text'})"
        files = license_files(package)
        if files:
            for name, text in files:
                applies.setdefault(text, []).append(f"{title}: {name}")
        else:
            name, text = standard_text(package, texts)
            authors = ", ".join(re.sub(r"\s*<[^>]*>", "", author) for author in package["authors"]) or "its authors"
            applies.setdefault(text, []).append(f"{title}: no text in the crate, {name} applies; copyright {authors}")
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
    os.chdir(Path(__file__).resolve().parents[1])
    tree = run("cargo", "tree", "--locked", "--workspace", "--target", TARGET, "--edges", "normal,no-proc-macro",
               "--prefix", "none", "--no-dedupe", "--format", "{p}")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET))
    documentation = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    out.mkdir(parents=True, exist_ok=True)
    text = render(linked_crates(tree, metadata["packages"]), documentation / "licenses")
    (out / "Rust-crates.txt").write_text(text, "utf-8")
    shutil.copyfile(documentation / "COPYRIGHT-library.html", out / "Rust-standard-library.html")


if __name__ == "__main__":
    main()
