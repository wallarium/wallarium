"""Build the downloadable Linux archive from finished release binaries.

The archive holds one directory, wallarium-<version>-x86_64-linux/, laid out as an engine-install
release (bin/, share/systemd/, release-info.json) plus the GUI data of gui-bundle, the installer
tools, install.sh and uninstall.sh. Nothing in it names the build machine: no absolute paths, no
user, no build time. The tar stream is deterministic for the same inputs and commit.
"""

import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import package as pkg  # noqa: E402
import package_engine as engine  # noqa: E402
from package import PackageError, require  # noqa: E402

CHECKOUT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = "x86_64-linux"
GNOME_EXTENSION = "wallarium@wallarium.github.io"
BINARIES = (*engine.ENGINE_BINARIES, *engine.GUI_BINARIES)
NOTICES = ("LICENSE", "THIRD-PARTY-NOTICES.md")
# Written next to the binaries by tools/crate_licenses.py.
CRATE_LICENSES = ("Rust-crates.txt", "Rust-standard-library.html")
EM_X86_64 = 62
STRIP = "/usr/bin/strip"
# The oldest glibc the archive runs on (Ubuntu 24.04; packaging/linux/build compiles against it), and the
# libavcodec majors of the FFmpeg releases it decodes with in hardware: 6, 7, 8 and 9.
GLIBC_FLOOR = (2, 39)
AVCODEC_MAJORS = (60, 61, 62, 63)
GLIBC_VERSION = re.compile(r"GLIBC_([0-9]+(?:\.[0-9]+)+)")
# A marker without a number: the loader understands DT_RELR, as glibc does since 2.36.
GLIBC_MARKERS = ("GLIBC_ABI_DT_RELR",)
ZSTD = ("zstd", "-19", "-T0", "-q", "-c")
REPOSITORY = "https://github.com/wallarium/wallarium"
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9.]+)?")

README = """Wallarium {version} for x86_64 Linux
{repository}

Install into your home directory (no root needed):

    ./install.sh

Options:
    --no-cef           do not download the browser runtime (no Web wallpapers)
    --no-start         install without starting the service or the tray
    --niri-autostart   start the tray from the niri config
    --help             all options

Updating: run install.sh from the newer archive. Removing: ./uninstall.sh
(--purge also removes settings and saved state).

Web wallpapers use the official CEF 158.0.7 build, downloaded by install.sh
and checked against its SHA-256.
"""


def workspace_version(cargo_toml):
    """version of [workspace.package] in Cargo.toml."""
    data, _ = pkg.read_small(cargo_toml, 1 << 20, "Cargo.toml")
    section = re.search(r"^\[workspace\.package\]\n(.*?)(?=^\[|\Z)", data.decode("utf-8"), re.M | re.S)
    require(section is not None, f"{cargo_toml}: no [workspace.package]")
    found = re.findall(r'^version = "([^"\n]+)"$', section.group(1), re.M)
    require(len(found) == 1, f"{cargo_toml}: expected one version in [workspace.package]")
    return found[0]


def check_x86_64(path):
    """A 64-bit little-endian x86_64 ELF executable."""
    pkg.check_elf(path, "release binary")
    with open(path, "rb") as stream:
        header = stream.read(20)
    require(len(header) == 20 and header[4] == 2 and header[5] == 1,
            f"release binary is not a 64-bit little-endian ELF: {path}")
    machine = int.from_bytes(header[18:20], "little")
    require(machine == EM_X86_64, f"release binary is not x86_64 (e_machine {machine}): {path}")


def dotted(version):
    return ".".join(str(part) for part in version)


def check_glibc(path, name):
    """The binary loads with glibc GLIBC_FLOOR: it requires no newer symbol version."""
    for library, versions in pkg.elf_dynamic(path, "release binary")[1].items():
        for version in versions:
            if not version.startswith("GLIBC_") or version in GLIBC_MARKERS:
                continue
            number = GLIBC_VERSION.fullmatch(version)
            require(number is not None and tuple(map(int, number.group(1).split("."))) <= GLIBC_FLOOR,
                    f"{name} requires {version} of {library}, the archive promises glibc {dotted(GLIBC_FLOOR)}; "
                    "build it with packaging/linux/build-archive.sh")


def builder_paths(target_dir, checkout, environ):
    """Absolute paths of the build machine that must not appear in a published binary."""
    paths = {checkout, target_dir}
    home = environ.get("HOME", "")
    if len(home.rstrip("/")) > 1:
        paths.add(home.rstrip("/"))
    cargo_home = environ.get("CARGO_HOME", "")
    if cargo_home.startswith("/"):
        paths.add(cargo_home.rstrip("/"))
    return sorted(path.encode() for path in paths if len(path) > 1)


def leaked_path(path, needles):
    """The first of `needles` found in the file, streamed with an overlap across blocks."""
    overlap = max(len(needle) for needle in needles) - 1
    tail = b""
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            window = tail + block
            for needle in needles:
                if needle in window:
                    return needle.decode(errors="replace")
            tail = window[-overlap:] if overlap else b""
    return None


def cef_version(checkout):
    """The browser runtime install.sh installs; a later install.sh keeps it while this release stays."""
    script = pkg.read_small(os.path.join(checkout, "packaging/linux/install.sh"), 1 << 20, "install.sh")[0]
    found = re.findall(r"^CEF_VERSION=([0-9.]+)$", script.decode("utf-8"), re.M)
    require(len(found) == 1, "packaging/linux/install.sh: expected one CEF_VERSION= line")
    return found[0]


def git(checkout, *arguments):
    try:
        done = subprocess.run(["git", "-C", checkout, *arguments], capture_output=True, text=True,
                              timeout=30, check=False)
    except OSError:
        return None
    return done.stdout.strip() if done.returncode == 0 and done.stdout.strip() else None


def archive_mtime(checkout, environ):
    value = environ.get("SOURCE_DATE_EPOCH")
    if value is not None:
        require(value.isdigit(), "SOURCE_DATE_EPOCH must be a non-negative integer")
        return int(value)
    commit_time = git(checkout, "log", "-1", "--format=%ct")
    return int(commit_time) if commit_time and commit_time.isdigit() else 0


def payload(target_dir, checkout, staging, strip, allow_missing_notices, err, environ):
    """{archive-relative path: (source file, mode)}; stripped binaries are written to staging."""
    rows = {}
    for name in BINARIES:
        source = os.path.join(target_dir, name)
        check_x86_64(source)
        copy = os.path.join(staging, name)
        shutil.copyfile(source, copy)
        os.chmod(copy, 0o755)
        if strip is not None:
            done = subprocess.run([strip, "--strip-debug", copy], capture_output=True, text=True, check=False)
            require(done.returncode == 0, f"{strip} --strip-debug {name}: {done.stderr.strip()[-400:]}")
        check_x86_64(copy)
        check_glibc(copy, name)
        majors = pkg.check_ffmpeg_linkage(copy, name, "release binary")
        require(name != pkg.FFMPEG_LOADER or majors == AVCODEC_MAJORS,
                f"{name} loads libavcodec {majors}, the archive promises {AVCODEC_MAJORS}; "
                "build it with packaging/linux/build-archive.sh")
        leak = leaked_path(copy, builder_paths(target_dir, checkout, environ))
        require(leak is None, f"{name} contains the build machine path {leak}; build it with "
                "packaging/linux/build-archive.sh")
        rows["bin/" + name] = (copy, 0o755)
    for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
        rows[engine.RELEASE_TEMPLATES + "/" + name] = (os.path.join(checkout, "dist/systemd", name), 0o644)
    data_dir = os.path.join(checkout, "crates/wlr-gui/data")
    for name, source in pkg.gui_release_files().items():
        rows[name] = (os.path.join(data_dir, source), 0o644)
    rows["share/licenses/CEF-bindings-LICENSE.txt"] = (
        os.path.join(checkout, "crates/wlr-web/tools/cef135/CEF-LICENSE.txt"), 0o644)
    rows["share/xdg/wallarium.desktop"] = (os.path.join(checkout, "dist/xdg/wallarium.desktop"), 0o644)
    for name in ("metadata.json", "extension.js", "layoutFeed.js", "wallpaperWindows.js"):
        rows[f"share/gnome-shell/extensions/{GNOME_EXTENSION}/{name}"] = (
            os.path.join(checkout, "dist/gnome", GNOME_EXTENSION, name), 0o644)
    for name in ("package.py", "package_engine.py"):
        rows["share/installer/" + name] = (os.path.join(checkout, "tools", name), 0o644)
    rows["share/installer/leftovers.sh"] = (os.path.join(checkout, "packaging/linux/leftovers.sh"), 0o644)
    for name in ("install.sh", "uninstall.sh"):
        rows[name] = (os.path.join(checkout, "packaging/linux", name), 0o755)
    notices = {name: os.path.join(checkout, name) for name in NOTICES}
    notices.update({"share/licenses/" + name: os.path.join(target_dir, "licenses", name) for name in CRATE_LICENSES})
    for name, source in notices.items():
        if os.path.isfile(source):
            rows[name] = (source, 0o644)
        else:
            require(allow_missing_notices, f"{source} is missing; a public archive needs it "
                    "(--allow-missing-notices builds a local test archive without it)")
            err.write(f"warning: {name} is missing; the archive is for local tests only\n")
    for name, (source, _) in rows.items():
        require(os.path.isfile(source) and not os.path.islink(source), f"missing {name}: {source}")
    return rows


def build(target_dir, out_dir, version=None, checkout=CHECKOUT, environ=None, strip=STRIP,
          allow_missing_notices=False, err=sys.stderr):
    environ = os.environ if environ is None else environ
    target_dir, out_dir = pkg.absolute(os.path.abspath(target_dir)), pkg.absolute(os.path.abspath(out_dir))
    version = version or workspace_version(os.path.join(checkout, "Cargo.toml"))
    require(VERSION.fullmatch(version) is not None, f"invalid version {version!r}")
    top = f"wallarium-{version}-{TARGET}"
    archive = os.path.join(out_dir, top + ".tar.zst")
    protocol = engine.wlr_control_protocol(os.path.join(checkout, "crates/wlr-control/src/protocol/envelope.rs"))
    mtime = archive_mtime(checkout, environ)
    os.makedirs(out_dir, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wallarium-archive-") as staging:
        rows = payload(target_dir, checkout, staging, strip, allow_missing_notices, err, environ)
        generated = {"README.txt": README.format(version=version, repository=REPOSITORY).encode()}
        digests = {name: pkg.file_digest(source, name) for name, (source, _) in rows.items()}
        digests.update({name: hashlib.sha256(data).hexdigest() for name, data in generated.items()})
        release_files = sorted(name for name in digests if name.startswith(("bin/", "share/")))
        identity = hashlib.sha256("".join(f"{name} {digests[name]}\n" for name in release_files).encode())
        release = f"{version}-{identity.hexdigest()[:12]}"
        require(engine.RELEASE_ID.fullmatch(release) is not None, f"invalid release id {release!r}")
        info = {"release": release, "version": version, "target": TARGET, "glibc": dotted(GLIBC_FLOOR),
                "control_protocol": protocol, "cef": cef_version(checkout),
                "commit": git(checkout, "rev-parse", "HEAD"), "sha256": {name: digests[name] for name in release_files}}
        generated["release-info.json"] = (json.dumps(info, indent=2, sort_keys=True) + "\n").encode()

        entries = {name: ("file", source, mode) for name, (source, mode) in rows.items()}
        entries.update({name: ("data", data, 0o644) for name, data in generated.items()})
        directories = sorted({os.path.dirname(name) for name in entries if "/" in name}
                             | {parent for name in entries for parent in parents(name)})

        temporary = archive + ".partial"
        with open(temporary, "wb") as output:
            compressor = subprocess.Popen(ZSTD, stdin=subprocess.PIPE, stdout=output)
            try:
                with tarfile.open(fileobj=compressor.stdin, mode="w|", format=tarfile.PAX_FORMAT) as tar:
                    tar.addfile(member(top, tarfile.DIRTYPE, 0o755, 0, mtime))
                    for directory in directories:
                        tar.addfile(member(top + "/" + directory, tarfile.DIRTYPE, 0o755, 0, mtime))
                    for name in sorted(entries):
                        kind, value, mode = entries[name]
                        if kind == "data":
                            tar.addfile(member(top + "/" + name, tarfile.REGTYPE, mode, len(value), mtime),
                                        io.BytesIO(value))
                        else:
                            with open(value, "rb") as stream:
                                size = os.fstat(stream.fileno()).st_size
                                tar.addfile(member(top + "/" + name, tarfile.REGTYPE, mode, size, mtime), stream)
            finally:
                compressor.stdin.close()
                status = compressor.wait()
            require(status == 0, f"zstd exited {status}")
            output.flush()
            os.fsync(output.fileno())
        os.rename(temporary, archive)
    digest = pkg.file_digest(archive, "archive")
    pkg.atomic_write(archive + ".sha256", f"{digest}  {os.path.basename(archive)}\n".encode(), 0o644)
    return {"status": "archived", "archive": archive, "sha256": digest, "bytes": os.path.getsize(archive),
            "release": release, "files": sorted(entries)}


def parents(name):
    parts = name.split("/")[:-1]
    return ["/".join(parts[:index]) for index in range(1, len(parts) + 1)]


def member(name, kind, mode, size, mtime):
    info = tarfile.TarInfo(name)
    info.type, info.mode, info.size, info.mtime = kind, mode, size, mtime
    info.uid = info.gid = 0
    info.uname = info.gname = "root"
    return info


def add_parser(commands):
    description = "build wallarium-<version>-x86_64-linux.tar.zst and its .sha256 from release binaries"
    child = commands.add_parser("release-archive", help=description, description=description)
    child.add_argument("--target-dir", required=True, help="cargo target/release with the seven release binaries")
    child.add_argument("--out-dir", required=True, help="directory for the archive and its .sha256")
    child.add_argument("--version", help="default: [workspace.package] version of Cargo.toml")
    child.add_argument("--allow-missing-notices", action="store_true",
                       help="build without LICENSE / THIRD-PARTY-NOTICES.md (local tests only)")


def run(args):
    try:
        result = build(args.target_dir, args.out_dir, args.version,
                       allow_missing_notices=args.allow_missing_notices)
    except (PackageError, OSError, UnicodeError, subprocess.SubprocessError) as error:
        print(f"package: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0
