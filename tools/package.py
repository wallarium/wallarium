#!/usr/bin/python3
"""Bundle, install or uninstall the desktop picker and tray. Dispatch engine-install, release-archive
and aur-bin-update."""

import argparse
import contextlib
import fcntl
import hashlib
import io
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import time
import uuid

MAX_JSON = 4 << 20
MAX_FILE = 4 << 30
MAX_DEPTH = 16
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK


class PackageError(Exception):
    """Invalid input or an installation operation that cannot proceed."""


def require(condition, message):
    if not condition:
        raise PackageError(message)


def fields(value, keys, label):
    require(isinstance(value, dict) and set(value) == set(keys), f"invalid {label} fields")


def absolute(value):
    require(isinstance(value, (str, Path)), "absolute path required")
    value = str(value)
    require(0 < len(value) <= 4096 and "\0" not in value and value.startswith("/"),
            "absolute path required")
    parts = value.split("/")[1:] if value != "/" else []
    require(all(part not in ("", ".", "..") for part in parts), "path must be normalized")
    return value


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate JSON key: {key}")
        result[key] = value
    return result


def decode(data):
    require(len(data) <= MAX_JSON, "JSON exceeds 4 MiB")
    try:
        value = json.loads(data, object_pairs_hook=unique_object,
                           parse_constant=lambda _: (_ for _ in ()).throw(PackageError("nonfinite JSON")))
    except (ValueError, RecursionError) as error:
        raise PackageError(f"invalid JSON: {error}") from error
    stack = [(value, 0)]
    while stack:
        item, depth = stack.pop()
        require(depth <= MAX_DEPTH, "JSON exceeds depth limit")
        if isinstance(item, dict):
            stack.extend((child, depth + 1) for child in item.values())
        elif isinstance(item, list):
            stack.extend((child, depth + 1) for child in item)
    return value


def encode(value):
    data = (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()
    require(len(data) <= MAX_JSON, "encoded JSON exceeds limit")
    return data


def regular(fd, label):
    info = os.fstat(fd)
    require(stat.S_ISREG(info.st_mode), f"not a regular file: {label}")
    require(not info.st_mode & (stat.S_ISUID | stat.S_ISGID | stat.S_ISVTX),
            f"special file mode: {label}")
    return info


# --- Desktop applications: picker and tray (decision `gui/install-after-merge-only`) -------------------------------
#
# A release directory carries `bin/wallarium-picker`, `bin/wallarium-tray`,
# their data under `share/gui/` and notices under `share/licenses/`.
# `gui-install` writes launcher entries, icons, the Plasma wallpaper type, the GNOME Shell extension and
# `install.json` under the XDG data home, and deletes what the release before had and this one has not.
# The picker, tray and manager read `install.json`. The installer adds a marked block to the niri
# config only with `--niri-autostart` (by default only when a
# StatusNotifierWatcher is on the session bus: `--tray-autostart`, decision `gui/tray-autostart-install-flag`).
# GUI install and uninstall print a plan and apply changes directly under the GUI lock.

GUI_BINARIES = ("wallarium-picker", "wallarium-tray")
GUI_DESKTOP = ("wallarium-picker.desktop", "wallarium-tray.desktop")
GUI_ICON = "wallarium"
GUI_PNG_SIZES = (22, 32, 48, 64, 128, 256)
# The Plasma wallpaper type that shows the wallpaper under the desktop icons (decision
# `platform/plasma-wallpaper-type`): file of the data directory -> its place in the installed package.
PLASMA_WALLPAPER = "plasma/wallpapers/io.github.wallarium"
PLASMA_FILES = {"plasma/metadata.json": "metadata.json", "plasma/main.qml": "contents/ui/main.qml",
                "plasma/Announce.qml": "contents/ui/Announce.qml", "plasma/main.xml": "contents/config/main.xml"}
# The extension through which GNOME Shell shows the wallpaper (decision
# `platform/gnome-desktop-window-and-extension`). It has the same place under `share` of a release and
# under the data home. The Shell reads it at login, and switching it on is the user's choice.
GNOME_UUID = "wallarium@wallarium.github.io"
GNOME_EXTENSION = "gnome-shell/extensions/" + GNOME_UUID
GNOME_FILES = ("metadata.json", "extension.js", "layoutFeed.js", "wallpaperWindows.js")
# Whole directories of ours in folders that Plasma and GNOME share with everybody.
OWN_FOLDERS = (PLASMA_WALLPAPER, GNOME_EXTENSION)
GUI_LICENSES = ("Slint-Royalty-free-2.0.md", "ksni-UNLICENSE.txt")
GUI_STATE = "wallarium/gui-install.json"
ROLE_PATHS = {"engine": "bin/wallarium"}
# Installation facts other programs read (format: docs/behavior/app.md, «Файл установки»).
INSTALL_FILE = "wallarium/install.json"
INSTALL_LOCK = "wallarium/.install-lock"
INSTALL_LOCK_FD = "WALLARIUM_INSTALL_LOCK_FD"
INSTALL_BUSY = "another installation or removal of Wallarium is running; nothing changed. Wait for its end and retry"
INSTALL_SCHEMA = 2
DEFAULT_LAUNCHER_NAME = "wallarium-session"  # dist/systemd Exec* use %h/.local/bin/<name>
DEFAULT_SERVICE_UNIT = "wallarium.service"  # dist/systemd/wallarium.service
SERVICE_UNIT = re.compile(r"(?![-])[A-Za-z0-9:_.@-]{1,242}(?<!@)\.service")
GUI_RELEASE_KEY = "X-Wallarium-Release"
NIRI_BEGIN = "// BEGIN wallarium tray"
NIRI_END = "// END wallarium tray"
# Tray autostart needs a panel that shows StatusNotifierItem icons (decision `gui/tray-autostart-install-flag`).
SNI_WATCHER = "org.kde.StatusNotifierWatcher"
TRAY_AUTOSTART = ("auto", "force", "off")
# niri starts the tray and the panel together, and the panel takes the watcher name later:
# the autostarted tray waits for it (the longest --wait-for-host the tray accepts).
TRAY_WAIT_SECONDS = 300
SYSTEM_BIN = ("/usr/bin", "/bin")  # session bus clients come from here, never from PATH
DBUS_DEST = ("org.freedesktop.DBus", "/org/freedesktop/DBus")
SNI_CLIENTS = (
    ("busctl", ["--user", "--no-pager", "--timeout=3", "call", *DBUS_DEST, "org.freedesktop.DBus",
                "NameHasOwner", "s", SNI_WATCHER], {"b true": True, "b false": False}),
    ("gdbus", ["call", "--session", "--timeout", "3", "--dest", DBUS_DEST[0], "--object-path", DBUS_DEST[1],
               "--method", "org.freedesktop.DBus.NameHasOwner", SNI_WATCHER], {"(true,)": True, "(false,)": False}),
    ("dbus-send", ["--session", "--print-reply", "--reply-timeout=3000", "--dest=" + DBUS_DEST[0], DBUS_DEST[1],
                   "org.freedesktop.DBus.NameHasOwner", "string:" + SNI_WATCHER],
     {"boolean true": True, "boolean false": False}),
)
MAX_GUI_FILE = 64 << 20
MAX_CONFIG = 4 << 20
# Paths written into .desktop Exec and KDL strings: no quoting or escaping is ever needed.
SAFE_PATH = re.compile(r"/[A-Za-z0-9/._+-]{1,4095}")


def gui_release_files():
    """Release-relative files of the GUI part -> source path relative to crates/wlr-gui/data."""
    rows = {"share/gui/" + name: name for name in GUI_DESKTOP}
    rows["share/gui/" + GUI_ICON + ".svg"] = GUI_ICON + ".svg"
    for size in GUI_PNG_SIZES:
        rows[f"share/gui/icons/{GUI_ICON}-{size}.png"] = f"icons/{GUI_ICON}-{size}.png"
    rows.update({"share/gui/" + name: name for name in PLASMA_FILES})
    rows.update({f"share/{GNOME_EXTENSION}/{name}": "gnome/" + name for name in GNOME_FILES})
    for name in GUI_LICENSES:
        rows["share/licenses/" + name] = "licenses/" + name
    return rows


def safe_path(value, label):
    value = absolute(value)
    require(SAFE_PATH.fullmatch(value) is not None,
            f"{label} must use only ASCII letters, digits and /._+- (no quoting in .desktop/KDL): {value}")
    return value


def read_small(path, limit, label, absent=False):
    """Bytes and mode of a regular file; never follows a symlink at the leaf."""
    try:
        opened = os.open(path, FILE_FLAGS)
    except FileNotFoundError:
        require(absent, f"missing {label}: {path}")
        return None, None
    except OSError as error:
        raise PackageError(f"cannot open {label} {path}: {error}") from error
    try:
        info = regular(opened, path)
    except PackageError:
        os.close(opened)
        raise
    with os.fdopen(opened, "rb") as stream:
        require(info.st_size <= limit, f"{label} exceeds {limit} bytes: {path}")
        data = stream.read(limit + 1)
        require(len(data) <= limit, f"{label} grew while reading: {path}")
        return data, stat.S_IMODE(info.st_mode)


def check_elf(path, label):
    """Header check only: release binaries are large (debuginfo), never read whole."""
    try:
        opened = os.open(path, FILE_FLAGS)
    except FileNotFoundError as error:
        raise PackageError(f"missing {label}: {path}") from error
    with os.fdopen(opened, "rb") as stream:
        info = regular(stream.fileno(), path)
        require(info.st_size <= MAX_FILE, f"{label} exceeds {MAX_FILE} bytes: {path}")
        require(stream.read(4) == b"\x7fELF", f"{label} is not an ELF executable: {path}")
        require(info.st_mode & 0o111, f"{label} is not executable: {path}")


# ELF64 dynamic linking (System V gABI, GNU symbol versioning): what `elf_dynamic` reads.
PT_LOAD, PT_DYNAMIC = 1, 2
DT_NULL, DT_NEEDED, DT_STRTAB, DT_STRSZ, DT_VERNEED, DT_VERNEEDNUM = 0, 1, 5, 10, 0x6FFFFFFE, 0x6FFFFFFF
ELF_PROGRAM_HEADER = struct.Struct("<IIQQQQQQ")
ELF_DYNAMIC_ENTRY = struct.Struct("<qQ")
ELF_VERNEED = struct.Struct("<HHIII")
ELF_VERNAUX = struct.Struct("<IHHII")
MAX_SYMBOL_VERSIONS = 4096
MAX_PROGRAM_HEADERS = 256
MAX_DYNAMIC_BYTES = 1 << 20
# FFmpeg's libraries: no binary links them, only the VA-API helper loads them, at run time and by the
# SONAMEs of the majors it was built for (decision `video/vaapi-ffmpeg-runtime-load`).
FFMPEG_LIBRARY = re.compile(r"lib(?:av[a-z]*|sw[a-z]*|postproc)\.so(?:\..*)?")
FFMPEG_LOADER = "wlr-video-hwdec"
AVCODEC_SONAME = re.compile(rb"libavcodec\.so\.([0-9]+)\0")


def elf_dynamic(path, label):
    """(needed, versions) of a little-endian ELF64 file: its DT_NEEDED names as `readelf -d` lists them,
    and the symbol versions it requires of each library as `readelf -V` does, {library: [version]}.
    Both are empty without PT_DYNAMIC.

    Reads only the headers, the dynamic section and the tables it names (bounded), never the whole
    binary (release binaries carry debug info)."""
    try:
        opened = os.open(path, FILE_FLAGS)
    except FileNotFoundError as error:
        raise PackageError(f"missing {label}: {path}") from error
    with os.fdopen(opened, "rb") as stream:
        size = regular(stream.fileno(), path).st_size

        def read(offset, length, what):
            require(0 <= offset and 0 <= length and offset + length <= size,
                    f"{label} {what} outside the file: {path}")
            stream.seek(offset)
            data = stream.read(length)
            require(len(data) == length, f"{label} {what} truncated: {path}")
            return data

        header = read(0, 64, "ELF header") if size >= 64 else None
        require(header is not None and header[:4] == b"\x7fELF" and header[4] == 2 and header[5] == 1,
                f"{label} has no little-endian ELF64 ELF header: {path}")
        phoff, = struct.unpack_from("<Q", header, 0x20)
        phentsize, phnum = struct.unpack_from("<HH", header, 0x36)
        require(phentsize == ELF_PROGRAM_HEADER.size and phnum <= MAX_PROGRAM_HEADERS,
                f"{label} has unsupported program headers: {path}")
        table = read(phoff, phentsize * phnum, "program headers")
        segments = [ELF_PROGRAM_HEADER.unpack_from(table, index * phentsize) for index in range(phnum)]
        dynamic = [segment for segment in segments if segment[0] == PT_DYNAMIC]
        if not dynamic:
            return [], {}
        require(len(dynamic) == 1, f"{label} has {len(dynamic)} dynamic sections: {path}")
        _, _, offset, _, _, filesz, _, _ = dynamic[0]
        require(filesz <= MAX_DYNAMIC_BYTES, f"{label} dynamic section exceeds {MAX_DYNAMIC_BYTES} bytes: {path}")
        entries = read(offset, filesz - filesz % ELF_DYNAMIC_ENTRY.size, "dynamic section")
        needed, tags = [], {}
        for tag, value in ELF_DYNAMIC_ENTRY.iter_unpack(entries):
            if tag == DT_NULL:
                break
            if tag == DT_NEEDED:
                needed.append(value)
            else:
                tags[tag] = value
        if not needed:
            return [], {}
        strtab, strsz = tags.get(DT_STRTAB), tags.get(DT_STRSZ)
        require(strtab is not None and strsz is not None and strsz <= MAX_DYNAMIC_BYTES,
                f"{label} dynamic section has no usable string table: {path}")

        def load(address, length, what):
            """`length` bytes at a virtual address: the PT_LOAD segment that maps it gives the offset."""
            mapped = [file_offset + address - vaddr
                      for kind, _, file_offset, vaddr, _, filesz, _, _ in segments
                      if kind == PT_LOAD and vaddr <= address and address + length <= vaddr + filesz]
            require(mapped, f"{label} {what} is not in a loaded segment: {path}")
            return read(mapped[0], length, what)

        strings = load(strtab, strsz, "dynamic string table")

        def text(start, what):
            end = strings.find(b"\0", start)
            require(start < strsz and end >= 0, f"{label} {what} outside its string table: {path}")
            return strings[start:end].decode("utf-8", errors="replace")

        names = [text(start, "DT_NEEDED") for start in needed]
        versions, seen = {}, 0
        record = tags.get(DT_VERNEED, 0)
        for _ in range(tags.get(DT_VERNEEDNUM, 0)):
            _, count, library, first, following = ELF_VERNEED.unpack(
                load(record, ELF_VERNEED.size, "version requirements"))
            seen += count + 1
            require(seen <= MAX_SYMBOL_VERSIONS, f"{label} requires too many symbol versions: {path}")
            required, entry = versions.setdefault(text(library, "version requirement"), []), record + first
            for _ in range(count):
                _, _, _, version, step = ELF_VERNAUX.unpack(load(entry, ELF_VERNAUX.size, "version requirements"))
                required.append(text(version, "version requirement"))
                entry += step
            record += following
        return names, versions


def check_ffmpeg_linkage(path, name, label):
    """No binary links FFmpeg: that ties it to one FFmpeg major, and costs ~32 ms and ~2000 page faults
    per start. `wlr-video-hwdec` must load at least one major (without the shim it refuses every video).
    Returns the libavcodec majors a binary loads at run time; () for every other binary."""
    ffmpeg = [library for library in elf_dynamic(path, label)[0] if FFMPEG_LIBRARY.fullmatch(library)]
    require(not ffmpeg, f"{label} {name} links FFmpeg ({', '.join(ffmpeg)}); "
            f"only {FFMPEG_LOADER} may use it, loaded at run time: {path}")
    if name != FFMPEG_LOADER:
        return ()
    with os.fdopen(os.open(path, FILE_FLAGS), "rb") as stream, \
            mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as image:
        majors = tuple(sorted({int(major) for major in AVCODEC_SONAME.findall(image)}))
    require(majors, f"{label} {name} loads no libavcodec (built without the VA-API shim?): {path}")
    return majors


def file_digest(path, label, absent=False):
    """Streamed sha256 of a regular file (no symlink at the leaf), or None when absent."""
    try:
        opened = os.open(path, FILE_FLAGS)
    except FileNotFoundError:
        require(absent, f"missing {label}: {path}")
        return None
    with os.fdopen(opened, "rb") as stream:
        info = regular(stream.fileno(), path)
        require(info.st_size <= MAX_FILE, f"{label} exceeds {MAX_FILE} bytes: {path}")
        hashed = hashlib.sha256()
        for block in iter(lambda: stream.read(1 << 20), b""):
            hashed.update(block)
        return hashed.hexdigest()


def copy_file(source, target, mode, expected):
    """Streamed atomic copy; the copy must hash to what was checked in the plan."""
    folder = os.path.dirname(target)
    temporary = os.path.join(folder, ".wer-" + uuid.uuid4().hex + ".tmp")
    opened = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        hashed = hashlib.sha256()
        with os.fdopen(opened, "wb") as output, os.fdopen(os.open(source, FILE_FLAGS), "rb") as stream:
            regular(stream.fileno(), source)
            for block in iter(lambda: stream.read(1 << 20), b""):
                hashed.update(block)
                output.write(block)
            output.flush()
            os.fchmod(output.fileno(), mode)
            os.fsync(output.fileno())
        require(hashed.hexdigest() == expected, f"file changed while copying: {source}")
        os.rename(temporary, target)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise
    directory_fd = os.open(folder, DIR_FLAGS)
    try:
        os.fsync(directory_fd)
    finally:
        os.close(directory_fd)


def gui_bundle(target_dir, release_dir, data_dir):
    """Add the GUI binaries, data and notices to a release payload; identical rerun is a no-op."""
    target_dir, release_dir, data_dir = absolute(target_dir), safe_path(release_dir, "release"), absolute(data_dir)
    require(os.path.isdir(release_dir) and not os.path.islink(release_dir),
            f"release directory must exist and not be a symlink: {release_dir}")
    rows = {"bin/" + name: (os.path.join(target_dir, name), 0o755) for name in GUI_BINARIES}
    for name, source in gui_release_files().items():
        rows[name] = (os.path.join(data_dir, source), 0o644)
    plan = []
    for name, (source, mode) in sorted(rows.items()):
        if mode == 0o755:
            check_elf(source, "GUI binary")
        wanted = file_digest(source, "GUI file")
        target = os.path.join(release_dir, name)
        existing = file_digest(target, "release file", absent=True)
        require(existing is None or existing == wanted,
                f"release already has different {name}; releases are immutable, use a new release ID")
        plan.append((source, target, mode, wanted, existing is None))
    added = []
    for source, target, mode, wanted, create in plan:
        if create:
            os.makedirs(os.path.dirname(target), mode=0o755, exist_ok=True)
            copy_file(source, target, mode, wanted)
            added.append(target)
    return {"status": "gui-bundled", "release": release_dir, "added": added,
            "files": sorted(rows)}


def atomic_write(path, data, mode):
    folder = os.path.dirname(path)
    temporary = os.path.join(folder, ".wer-" + uuid.uuid4().hex + ".tmp")
    opened = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        with os.fdopen(opened, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fchmod(stream.fileno(), mode)
            os.fsync(stream.fileno())
        os.rename(temporary, path)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise
    # The folder may be a link, as the rename above goes through it: ~/.local/bin of a dotfiles user.
    directory_fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        os.fsync(directory_fd)
    finally:
        os.close(directory_fd)


def render_desktop(data, binary, release_dir):
    """Point every Exec at the release binary; add TryExec and the managed-release key."""
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise PackageError(f"{binary}.desktop is not UTF-8") from error
    path = release_dir + "/bin/" + binary
    lines = text.splitlines(keepends=True)
    result, group, main_exec = [], None, False
    for line in lines:
        stripped = line.rstrip("\n")
        if stripped.startswith("["):
            group = stripped
        if stripped.startswith(("TryExec=", GUI_RELEASE_KEY + "=")):
            continue
        if stripped.startswith("Exec="):
            command = stripped[len("Exec="):].split(" ")
            require(command[0] == binary, f"{binary}.desktop Exec does not start with {binary}")
            result.append("Exec=" + " ".join([path, *command[1:]]) + "\n")
            if group == "[Desktop Entry]" and not main_exec:
                main_exec = True
                result.append("TryExec=" + path + "\n")
                result.append(GUI_RELEASE_KEY + "=" + release_dir + "\n")
            continue
        result.append(line)
    require(main_exec, f"{binary}.desktop has no Exec in [Desktop Entry]")
    return "".join(result).encode()


def niri_block(tray):
    return (f"{NIRI_BEGIN} (tools/package.py gui-install; remove with gui-uninstall --niri-autostart)\n"
            f'spawn-at-startup "{tray}" "--wait-for-host" "{TRAY_WAIT_SECONDS}"\n'
            f"{NIRI_END}\n")


def niri_find(lines):
    begins = [index for index, line in enumerate(lines) if line.strip().startswith(NIRI_BEGIN)]
    ends = [index for index, line in enumerate(lines) if line.strip().startswith(NIRI_END)]
    if not begins and not ends:
        return None
    require(len(begins) == 1 and len(ends) == 1 and begins[0] < ends[0],
            f"niri config has damaged '{NIRI_BEGIN}' / '{NIRI_END}' markers; fix them by hand")
    return begins[0], ends[0]


def niri_edit(data, block):
    """Replace, append or (block=None) remove the marked block; other bytes stay as they are."""
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise PackageError("niri config is not UTF-8") from error
    lines = text.splitlines(keepends=True)
    found = niri_find(lines)
    insert = [] if block is None else block.splitlines(keepends=True)
    if found is not None:
        begin, end = found
        tail = lines[end + 1:]
        if lines[end].endswith("\n") or not insert:
            lines = lines[:begin] + insert + tail
        else:  # The block was the unterminated last line: keep the file unterminated.
            lines = lines[:begin] + insert[:-1] + [insert[-1].rstrip("\n")] + tail
    elif insert:
        if lines and not lines[-1].endswith("\n"):
            lines[-1] += "\n"
        lines += insert
    return "".join(lines).encode()


def niri_current_tray(data):
    lines = data.decode("utf-8", errors="replace").splitlines()
    found = niri_find(lines)
    if found is None:
        return None
    for line in lines[found[0] + 1:found[1]]:
        match = re.fullmatch(r'\s*spawn-at-startup\s+"([^"]*)"(?:\s+"[^"]*")*\s*', line)
        if match:
            return match.group(1)
    return ""


def sni_watcher_present(environ=None):
    """One NameHasOwner(org.kde.StatusNotifierWatcher) on the session bus with the first client
    found (busctl, gdbus, dbus-send). (True|False, how) when a client answered, (None, why) when
    none could; the tests replace this function."""
    environ = dict(os.environ if environ is None else environ)
    failures = []
    for name, arguments, answers in SNI_CLIENTS:
        program = next((folder + "/" + name for folder in SYSTEM_BIN
                        if os.access(folder + "/" + name, os.X_OK)), None)
        if program is None:
            continue
        try:
            run = subprocess.run([program, *arguments], stdin=subprocess.DEVNULL, capture_output=True,
                                 timeout=5, env=environ, check=False)
        except (OSError, subprocess.TimeoutExpired) as error:
            failures.append(f"{name}: {error}")
            continue
        lines = run.stdout.decode(errors="replace").strip().splitlines()
        answer = answers.get(lines[-1].strip()) if run.returncode == 0 and lines else None
        if answer is not None:
            return answer, name
        detail = run.stderr.decode(errors="replace").strip().splitlines()
        failures.append(f"{name}: " + (detail[-1] if detail else f"exit {run.returncode}"))
    if not failures:
        return None, "no session bus client (busctl, gdbus, dbus-send) in " + ", ".join(SYSTEM_BIN)
    return None, "; ".join(failures)


def tray_host_decision(mode, environ, probe):
    """(autostart allowed, note) for --tray-autostart auto|force|off."""
    require(mode in TRAY_AUTOSTART, f"--tray-autostart must be one of {', '.join(TRAY_AUTOSTART)}: {mode!r}")
    if mode == "off":
        return False, "tray autostart off (--tray-autostart off)"
    if mode == "force":
        return True, "tray autostart forced (--tray-autostart force): the session bus was not checked"
    present, how = probe(environ)
    if present:
        return True, f"{SNI_WATCHER} is on the session bus (asked with {how}): the tray can show its icon"
    reason = (f"no {SNI_WATCHER} on the session bus (asked with {how})" if present is False
              else f"could not check for {SNI_WATCHER}: {how}")
    return False, (reason + "; tray autostart not configured: the tray would have nowhere to show its icon "
                   "and exit with code 3. On GNOME enable the 'AppIndicator and KStatusNotifierItem Support' "
                   "extension and rerun; the picker works without the tray (applications menu). "
                   "--tray-autostart force overrides")


# --- The running tray across gui-install (decision `gui/install-replaces-running-tray`) -------------------------------------
#
# The tray has no single-instance guard and runs from the release it was started from, so a
# reinstall that only rewrites files leaves the old tray running (or none, when the old one was
# stopped by hand). gui-install therefore replaces it: trays started as transient user units
# `wallarium-tray-*` and processes whose executable is exactly the previous or new release's
# tray are stopped (by unit, or by PID after re-reading /proc/PID/exe), and the new release's
# tray starts as `systemd-run --user --unit=wallarium-tray-<ts>`. Only when tray autostart is
# allowed (a StatusNotifierWatcher is there or --tray-autostart force): without one the tray
# would exit with code 3.

TRAY_UNIT_PREFIX = "wallarium-tray-"
TRAY_UNIT = re.compile(r"wallarium-tray-[A-Za-z0-9_.:-]{1,200}\.service")
TRAY_STOP_SECONDS = 3.0
TRAY_SETTLE_SECONDS = 1.5


class TrayControl:
    """The user's running trays through systemctl/systemd-run and /proc; tests pass a fake with
    the same four methods."""

    def __init__(self, environ=None):
        self.environ = dict(os.environ if environ is None else environ)

    def _run(self, *arguments):
        program = next((folder + "/" + arguments[0] for folder in SYSTEM_BIN
                        if os.access(folder + "/" + arguments[0], os.X_OK)), None)
        require(program is not None, f"{arguments[0]} not found in {', '.join(SYSTEM_BIN)}")
        try:
            return subprocess.run([program, *arguments[1:]], stdin=subprocess.DEVNULL, capture_output=True,
                                  timeout=20, env=self.environ, check=False)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise PackageError(f"{arguments[0]}: {error}") from error

    @staticmethod
    def _exe(pid):
        try:
            return os.readlink(f"/proc/{pid}/exe")
        except OSError:
            return None

    def running(self, binaries):
        """[{"unit", "pid", "binary"}]: running tray units, then processes running one of `binaries`."""
        trays, seen = [], set()
        run = self._run("systemctl", "--user", "list-units", "--type=service", "--state=running", "--plain",
                        "--no-legend", "--no-pager", TRAY_UNIT_PREFIX + "*")
        if run.returncode == 0:
            for line in run.stdout.decode(errors="replace").splitlines():
                unit = line.split()[0] if line.split() else ""
                if TRAY_UNIT.fullmatch(unit) is None:
                    continue
                shown = self._run("systemctl", "--user", "show", "-p", "MainPID", "--value", unit)
                pid = shown.stdout.decode(errors="replace").strip() if shown.returncode == 0 else ""
                pid = int(pid) if pid.isdigit() and pid != "0" else None
                trays.append({"unit": unit, "pid": pid, "binary": self._exe(pid) if pid else None})
                seen.add(pid)
        wanted = {os.path.realpath(binary) for binary in binaries}  # /proc has no links in its paths
        for name in os.listdir("/proc"):
            if name.isdigit() and int(name) not in seen and self._exe(name) in wanted:
                trays.append({"unit": None, "pid": int(name), "binary": self._exe(name)})
        return trays

    def stop(self, tray):
        if tray["unit"] is not None:
            run = self._run("systemctl", "--user", "stop", tray["unit"])
            require(run.returncode == 0, f"systemctl --user stop {tray['unit']}: "
                    + run.stderr.decode(errors="replace").strip())
            return
        pid = tray["pid"]
        if self._exe(pid) != tray["binary"]:
            return  # already gone (or the PID now belongs to someone else)
        os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + TRAY_STOP_SECONDS
        while time.monotonic() < deadline:
            if self._exe(pid) != tray["binary"]:
                return
            time.sleep(0.05)
        raise PackageError(f"tray PID {pid} did not exit within {TRAY_STOP_SECONDS:g} s")

    def start(self, unit, binary):
        run = self._run("systemd-run", "--user", "--unit=" + unit, "--collect", "--quiet", binary)
        require(run.returncode == 0, f"systemd-run --user --unit={unit} {binary}: "
                + run.stderr.decode(errors="replace").strip())

    def active(self, unit):
        time.sleep(TRAY_SETTLE_SECONDS)
        return self._run("systemctl", "--user", "is-active", "--quiet", unit).returncode == 0


def tray_unit_name():
    return TRAY_UNIT_PREFIX + time.strftime("%Y%m%d-%H%M%S") + ".service"


def tray_plan(control, tray, previous_release):
    """What to do with the running trays: (old trays, new unit or None, notes)."""
    binaries = [tray]
    if previous_release:
        binaries.append(previous_release.rstrip("/") + "/bin/wallarium-tray")
    old = control.running(binaries)
    if len(old) == 1 and old[0]["binary"] == os.path.realpath(tray):
        return [], None, [f"the tray of this release is already running ({old[0]['unit'] or 'PID %d' % old[0]['pid']})"]
    unit = tray_unit_name()
    notes = [f"stop the running tray {row['unit'] or 'PID %d' % row['pid']} ({row['binary'] or '?'})" for row in old]
    notes.append(f"start the tray: systemd-run --user --unit={unit} {tray}")
    return old, unit, notes


def tray_replace(control, old, unit, tray):
    """Stop `old`, start `tray` as `unit`; a dict for the result, never raises."""
    outcome = {"stopped": [], "unit": unit, "running": False, "error": None}
    try:
        for row in old:
            control.stop(row)
            outcome["stopped"].append(row["unit"] or row["pid"])
        control.start(unit, tray)
        outcome["running"] = control.active(unit)
        if not outcome["running"]:
            outcome["error"] = (f"{unit} is not running after start; see journalctl --user -u {unit} "
                                "(exit code 3: no StatusNotifierWatcher)")
    except (PackageError, OSError) as error:
        outcome["error"] = str(error)
    return outcome


def gui_locations(data_home=None, niri_config=None, environ=None):
    environ = os.environ if environ is None else environ
    home = environ.get("HOME")
    def xdg(name, fallback):
        value = environ.get(name)
        if value and value.startswith("/"):
            return value
        require(home and home.startswith("/"), f"HOME or {name} must be an absolute path")
        return home.rstrip("/") + fallback
    data_home = absolute(data_home or xdg("XDG_DATA_HOME", "/.local/share"))
    niri_config = absolute(niri_config or xdg("XDG_CONFIG_HOME", "/.config") + "/niri/config.kdl")
    try:
        unit_dir = xdg("XDG_CONFIG_HOME", "/.config") + "/systemd/user"
    except PackageError:
        unit_dir = None  # only used for a note
    return {"data_home": data_home, "niri_config": niri_config, "unit_dir": unit_dir}


# install.json `workers` key -> the release binary (decision `packaging/worker-paths-install-property`: the manager takes its trusted
# helpers from the installation, not from assignments).
INSTALL_WORKERS = {"shader": "bin/wlr-shader-worker", "script": "bin/wlr-script-worker",
                   "cef_helper": "bin/wlr-cef-helper", "video_hwdec": "bin/wlr-video-hwdec"}


def release_workers(release_dir):
    """`workers` of install.json: the helper binaries this release has, by absolute path."""
    return {key: absolute(release_dir + "/" + rel) for key, rel in INSTALL_WORKERS.items()
            if os.path.isfile(release_dir + "/" + rel)}


def install_record(service_unit, launcher=None, engine=None, workers=None, cef_runtime=None):
    """Build install.json with the service, executable paths and trusted helper paths."""
    if service_unit is not None:
        require(SERVICE_UNIT.fullmatch(service_unit) is not None,
                f"service unit must be a plain NAME.service: {service_unit!r}")
    record = {"version": INSTALL_SCHEMA, "service_unit": service_unit}
    for key, value in (("launcher", launcher), ("engine", engine)):
        if value is not None:
            record[key] = absolute(value)
    if workers:
        require(set(workers) <= set(INSTALL_WORKERS), f"unknown worker roles: {sorted(workers)}")
        record["workers"] = {key: absolute(value) for key, value in workers.items()}
    if cef_runtime is not None:
        record["cef_runtime"] = absolute(cef_runtime)
    return encode(record)


def cef_runtime_from_record(data):
    """Read the explicit CEF runtime preference from a previous install record."""
    if data is None:
        return None
    try:
        value = decode(data)
        if isinstance(value, dict) and isinstance(value.get("cef_runtime"), str):
            return absolute(value["cef_runtime"])
    except PackageError:
        return None
    return None


def existing_cef_runtime(path):
    try:
        data, _ = read_small(path, 64 << 10, "install.json", absent=True)
    except PackageError:
        return None
    return cef_runtime_from_record(data)


def gui_targets():
    """Place of an installed file in the data home -> release-relative source."""
    rows = {"applications/" + name: "share/gui/" + name for name in GUI_DESKTOP}
    rows[f"icons/hicolor/scalable/apps/{GUI_ICON}.svg"] = f"share/gui/{GUI_ICON}.svg"
    for size in GUI_PNG_SIZES:
        rows[f"icons/hicolor/{size}x{size}/apps/{GUI_ICON}.png"] = f"share/gui/icons/{GUI_ICON}-{size}.png"
    for source, target in PLASMA_FILES.items():
        rows[f"{PLASMA_WALLPAPER}/{target}"] = "share/gui/" + source
    for name in GNOME_FILES:
        rows[f"{GNOME_EXTENSION}/{name}"] = f"share/{GNOME_EXTENSION}/{name}"
    return rows


def link_in_place(data_home, name):
    """The link that stands where the installed file `name` or a folder of ours above it belongs, or None.
    The folders above ours are the user's, who may keep them elsewhere: links there are written through."""
    parts = name.split("/")
    own = next((folder.count("/") + 1 for folder in OWN_FOLDERS if name.startswith(folder + "/")), len(parts))
    for count in range(own, len(parts) + 1):
        path = "/".join([data_home, *parts[:count]])
        if os.path.islink(path):
            return path
    return None


def install_changes(data_home, files):
    """The changes that put `files` ({place in the data home: bytes}) there. A link in the place of one of
    them or of a folder of ours is removed, not followed: what it points at belongs to somebody else."""
    links, changes = {}, []
    for name, data in files.items():
        link = link_in_place(data_home, name)
        if link is not None:
            links.setdefault(link, Unlink(link))
        changes.append(Change(f"{data_home}/{name}", data, link=link))
    return [*links.values(), *changes]


def vanished_changes(data_home, recorded, installed):
    """(changes, notes): delete what gui-install recorded and the list `installed` no longer names. A file
    changed since then stays."""
    changes, notes = [], []
    for name in sorted(set(recorded) - set(installed)):
        path, link = f"{data_home}/{name}", link_in_place(data_home, name)
        if link not in (None, path) or not os.path.lexists(path):
            continue  # Not our folder any more, or gone.
        change = Change(path, None) if link is None and os.path.isfile(path) else None
        if change is not None and hashlib.sha256(change.before).hexdigest() == recorded[name]:
            changes.append(change)
        else:
            notes.append(f"left in place (no longer part of Wallarium, but changed since it was installed): {path}")
    return changes, notes


def remove_empty_folders(data_home, changes):
    """Remove the folders that the deleted files leave empty. Nothing records who created them, but an empty
    one holds nothing, and whoever needs it creates it, as gui-install does."""
    for change in changes:
        if change.kind != "delete" or not change.path.startswith(data_home + "/"):
            continue
        folder = os.path.dirname(change.path)
        while folder != data_home:
            try:
                os.rmdir(folder)
            except OSError:
                break
            folder = os.path.dirname(folder)


def gnome_advice(data_home, changes, recorded, installed, environ):
    """What is left to the user where GNOME Shell is installed. `recorded` is None without a record."""
    environ = os.environ if environ is None else environ
    if shutil.which("gnome-shell", path=environ.get("PATH", "")) is None:
        return []

    def extension(files):
        return {name: digest for name, digest in files.items() if name.startswith(GNOME_EXTENSION + "/")}

    folder = f"{data_home}/{GNOME_EXTENSION}"
    # The record is written last: after an interrupted installation the files are new and the record is not.
    # The record of 0.1.0 does not name the extension, which its install.sh copied; the files decide alone.
    before = {} if recorded is None else extension(recorded)
    changed = (recorded is None or (before and before != extension(installed))
               or any(change.path.startswith(folder + "/") and change.kind != "unchanged" for change in changes))
    return [f"GNOME (49 or newer) shows wallpapers only through the Wallarium extension, installed in {folder}:",
            *(["  log out and in, so that GNOME loads it"] if changed else []),
            f"  gnome-extensions enable {GNOME_UUID}"]


class Unlink:
    """A link that is removed so that an ordinary file or folder can take its place; its target stays."""

    kind, label = "unlink", None

    def __init__(self, path):
        self.path = path
        self.real = os.readlink(path)  # shown in the plan
        self.folder = os.path.dirname(path)

    def apply(self):
        os.unlink(self.path)


class Change:
    """One file the operation creates, replaces or deletes (after=None)."""

    def __init__(self, path, after, mode=0o644, label=None, absent_ok=True, link=None):
        """`link` is the path itself or a folder above it: a link that goes before this change, so nothing
        is there yet."""
        self.path = path                     # what the user sees
        self.real = path                     # what is written (a symlinked niri config: its target)
        self.label = label
        if link is None and os.path.islink(path):
            require(label == "niri", f"refusing to replace a symlink: {path}")
            self.real = os.path.realpath(path)
            require(self.real.startswith("/") and os.path.isfile(self.real),
                    f"niri config symlink does not point at a regular file: {path}")
        self.created_dirs = []
        self.folder = os.path.dirname(self.real)  # the nearest one that is there
        while after is not None:
            if link is None or not (self.folder + "/").startswith(link + "/"):
                if os.path.isdir(self.folder):
                    break
                require(not os.path.lexists(self.folder), f"not a directory: {self.folder}")
            self.created_dirs.append(self.folder)
            self.folder = os.path.dirname(self.folder)
        self.before, before_mode = (None, None) if link is not None else read_small(
            self.real, MAX_CONFIG if label == "niri" else MAX_GUI_FILE, "existing file", absent=absent_ok)
        self.mode = before_mode if (before_mode is not None and label == "niri") else mode
        self.after = after

    @property
    def kind(self):
        if self.before == self.after:
            return "unchanged" if self.after is not None else "absent"
        if self.after is None:
            return "delete"
        if self.before is None:
            return "create"
        return "modify" if self.label == "niri" else "replace"

    def apply(self):
        if self.after is None:
            os.unlink(self.real)
            return
        for folder in reversed(self.created_dirs):
            with contextlib.suppress(FileExistsError):
                os.mkdir(folder, 0o755)
        atomic_write(self.real, self.after, self.mode)


def plan_text(title, changes, notes):
    import difflib
    out = [title]
    for change in changes:
        shown = change.path + (f" -> {change.real}" if change.real != change.path else "")
        out.append(f"  {change.kind:<9} {shown}")
    for change in changes:
        if change.label == "niri" and change.kind not in ("unchanged", "absent"):
            before = (change.before or b"").decode("utf-8", errors="replace").splitlines(keepends=True)
            after = (change.after or b"").decode("utf-8", errors="replace").splitlines(keepends=True)
            diff = "".join(difflib.unified_diff(before, after, change.path, change.path + " (after)"))
            out.append(diff.rstrip("\n"))
    out.extend("note: " + note for note in notes)
    return "\n".join(out) + "\n"


ENGINE_LINE = re.compile(r"^engine='([^'\n]+)'$", re.M)


def launcher_engine(data):
    """Read the absolute engine path from the launcher's engine assignment."""
    found = ENGINE_LINE.findall(data.decode("utf-8", errors="replace"))
    require(len(found) == 1, "the installed launcher has no single engine='...' line; install by hand")
    return absolute(found[0])


@contextlib.contextmanager
def install_lock(data_home, environ=None):
    """One installation or removal at a time, for all of it: install.sh and uninstall.sh hold this lock from
    their first change to the last and hand it to the commands they run as a descriptor in INSTALL_LOCK_FD."""
    path = data_home + "/" + INSTALL_LOCK

    def is_the_lock(descriptor):
        with contextlib.suppress(OSError):
            return os.path.samestat(os.fstat(descriptor), os.lstat(path))
        return False

    given = (os.environ if environ is None else environ).get(INSTALL_LOCK_FD, "")
    lock = int(given) if given.isdecimal() and is_the_lock(int(given)) else None
    own = lock is None
    if own:
        os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
        lock = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        try:
            # The lock belongs to the open file: on the descriptor of its holder this changes nothing.
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise PackageError(INSTALL_BUSY) from error
        # A removal takes the file away at its end, and then a lock on it stops nobody.
        require(is_the_lock(lock), INSTALL_BUSY)
        yield
    finally:
        if own:
            os.close(lock)


def run_gui(title, changes, notes, dry_run, out):
    active = [change for change in changes if change.kind not in ("unchanged", "absent")]
    out.write(plan_text(title, changes, notes))
    for change in active:
        require(os.access(change.folder, os.W_OK | os.X_OK), f"cannot write to {change.folder}; nothing changed")
    if dry_run:
        out.write("dry-run: nothing changed\n")
        return {"status": "dry-run", "changes": len(active)}
    if not active:
        out.write("nothing to change\n")
        return {"status": "unchanged", "changes": 0}
    for change in active:
        change.apply()
    return {"status": "applied", "changes": len(active)}


def require_engine_release(release_dir, launcher, engine):
    """Keep the GUI and worker paths on the release named by the installed launcher."""
    if launcher is None:
        return
    launcher = absolute(launcher)
    if not os.path.lexists(launcher):
        return
    data, _ = read_small(launcher, MAX_GUI_FILE, "launcher")
    installed = launcher_engine(data)
    engine_release = os.path.dirname(os.path.dirname(installed))
    require(engine_release == release_dir,
            f"the GUI release {release_dir} differs from the installed engine release ({engine_release}, "
            f"launcher {launcher}); install the GUI from {engine_release}, or engine-install {release_dir} first; "
            "nothing changed")
    require(engine is None or absolute(engine) == installed,
            f"--engine {engine} differs from the engine of the installed launcher {launcher} ({installed}); "
            "nothing changed")


def gui_install(release_dir, niri_autostart=False, dry_run=False, data_home=None, niri_config=None,
                environ=None, out=sys.stdout, service_unit=DEFAULT_SERVICE_UNIT,
                launcher=None, engine=None, tray_autostart="auto",
                sni_probe=None, cef_runtime=None, tray_control=None, tray_restart=True, engine_pending=False):
    """`engine_pending`: engine-install has not switched to this release yet (a plan only)."""
    release_dir = safe_path(release_dir, "release")
    locations = gui_locations(data_home, niri_config, environ)
    require(tray_autostart in TRAY_AUTOSTART,
            f"--tray-autostart must be one of {', '.join(TRAY_AUTOSTART)}: {tray_autostart!r}")
    require(not (niri_autostart and tray_autostart == "off"),
            "--niri-autostart contradicts --tray-autostart off; nothing changed")
    # launcher: the unit's Exec* convention (%h/.local/bin/...) unless given; engine: the release's
    # own bin/wallarium when it has one. Either may stay unknown: the field is then omitted.
    if launcher is None:
        home = (os.environ if environ is None else environ).get("HOME")
        if home and home.startswith("/"):
            launcher = home.rstrip("/") + "/.local/bin/" + DEFAULT_LAUNCHER_NAME
    if engine is None and os.path.isfile(release_dir + "/" + ROLE_PATHS["engine"]):
        engine = release_dir + "/" + ROLE_PATHS["engine"]
    if not engine_pending:
        require_engine_release(release_dir, launcher, engine)
    install_path = locations["data_home"] + "/" + INSTALL_FILE
    if cef_runtime is None:
        cef_runtime = existing_cef_runtime(install_path)
    for name in GUI_BINARIES:
        check_elf(release_dir + "/bin/" + name, "GUI binary")
    record = install_record(service_unit, launcher, engine, release_workers(release_dir), cef_runtime)
    tray = release_dir + "/bin/wallarium-tray"
    files = {}
    for name, source in gui_targets().items():
        data, _ = read_small(release_dir + "/" + source, MAX_GUI_FILE, "release GUI file")
        if name.endswith(".desktop"):
            data = render_desktop(data, os.path.basename(name)[:-len(".desktop")], release_dir)
        files[name] = data
    files[INSTALL_FILE] = record
    installed = {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}
    changes = install_changes(locations["data_home"], files)
    niri = locations["niri_config"]
    niri_exists = os.path.lexists(niri)
    if niri_autostart and not niri_exists:
        raise PackageError(f"niri config not found: {niri}; nothing changed (the installer never creates it; "
                           "pass --niri-config or rerun without --niri-autostart)")
    tray_allowed, tray_note = tray_host_decision(tray_autostart, environ, sni_probe or sni_watcher_present)
    notes = [tray_note]
    managed_niri = None
    if niri_autostart and tray_allowed:
        change = Change(niri, None, label="niri", absent_ok=False)
        change.after = niri_edit(change.before, niri_block(tray))
        changes.append(change)
        managed_niri = niri
    elif niri_exists and not tray_allowed:
        data, _ = read_small(os.path.realpath(niri), MAX_CONFIG, "niri config", absent=True)
        current = niri_current_tray(data) if data is not None else None
        if niri_autostart:
            notes.append(f"--niri-autostart: niri tray block not written ({niri})")
        if current is not None:
            notes.append(f"the existing niri tray block ({current or '?'}) is kept; "
                         f"remove it with gui-uninstall --niri-autostart ({niri})")
    elif niri_exists and tray_allowed:
        data, _ = read_small(os.path.realpath(niri), MAX_CONFIG, "niri config", absent=True)
        current = niri_current_tray(data) if data is not None else None
        if current is None:
            notes.append(f"tray autostart in niri not configured; add it with --niri-autostart ({niri})")
        elif niri_edit(data, niri_block(tray)) != data:
            # The marked block is ours: keep it on the release being installed, otherwise
            # it would point at a release that a later update removes.
            change = Change(niri, None, label="niri", absent_ok=False)
            change.after = niri_edit(change.before, niri_block(tray))
            changes.append(change)
            managed_niri = niri
            notes.append(f"niri autostart block moved from {current or '?'} to {tray}" if current != tray
                         else f"niri autostart block of {tray} updated")
    elif not niri_exists:
        notes.append(f"niri config not found ({niri}); tray autostart not configured")
    previous = gui_state(locations["data_home"])
    recorded = previous["files"] if previous is not None else None
    vanished, vanished_notes = vanished_changes(locations["data_home"], recorded or {}, installed)
    changes.extend(vanished)
    notes.extend(vanished_notes)
    advice = gnome_advice(locations["data_home"], changes, recorded, installed, environ)
    if service_unit is None:
        notes.append(f"install.json: no service unit; the picker and tray offer no service start/stop ({install_path})")
    elif locations["unit_dir"] and not os.path.lexists(locations["unit_dir"] + "/" + service_unit):
        notes.append(f"service unit {service_unit} not found in {locations['unit_dir']}; install it from "
                     "dist/systemd (packaging.md) or pass --service-unit/--no-service")
    state = {"version": 1, "release": release_dir, "niri_config": managed_niri,
             "files": {f"{locations['data_home']}/{name}": digest for name, digest in installed.items()}}
    if managed_niri is None and previous is not None:
        state["niri_config"] = previous.get("niri_config")
    changes.append(Change(locations["data_home"] + "/" + GUI_STATE, encode(state), 0o600))
    old_trays, tray_unit = [], None
    if tray_allowed and tray_restart:
        control = tray_control or TrayControl(environ)
        try:
            old_trays, tray_unit, tray_notes = tray_plan(control, tray, (previous or {}).get("release"))
            notes.extend(tray_notes)
        except (PackageError, OSError) as error:
            notes.append(f"the running tray was not checked ({error}); start it with: {tray} &")
    elif tray_allowed:
        notes.append("the tray is not restarted (--no-tray-restart); start it with: " + tray + " &")
    title = f"gui-install {release_dir}:"
    if dry_run:
        result = run_gui(title, changes, notes, True, out)
        return {**result, "release": release_dir, "tray_autostart": tray_allowed, "advice": advice}
    with install_lock(locations["data_home"], environ):
        result = run_gui(title, changes, notes, False, out)
        remove_empty_folders(locations["data_home"], changes)
        if tray_unit is not None and result["status"] == "unchanged" and old_trays:
            # Files unchanged: the running tray is left as it is.
            out.write("note: files unchanged; the running tray is left as it is\n")
            tray_unit = None
        tray_result = tray_replace(control, old_trays, tray_unit, tray) if tray_unit is not None else None
    if tray_result is not None:
        out.write(f"tray: {tray_unit} " + ("running" if tray_result["running"] else "NOT running")
                  + (f" ({tray_result['error']})" if tray_result["error"] else "") + "\n")
        result = {**result, "tray": tray_result}
    return {**result, "release": release_dir, "tray_autostart": tray_allowed, "advice": advice}


def gui_check(release_dir, **options):
    """Refuse what gui-install would refuse, before engine-install switches the engine to this release. A
    running tray is not looked for."""
    return gui_install(release_dir, **{**options, "dry_run": True, "tray_restart": False}, out=io.StringIO(),
                       engine_pending=True)


def gui_state(data_home):
    data, _ = read_small(data_home + "/" + GUI_STATE, MAX_JSON, "GUI install state", absent=True)
    if data is None:
        return None
    value = decode(data)
    fields(value, {"version", "release", "files", "niri_config"}, "GUI install state")
    require(value["version"] == 1 and isinstance(value["files"], dict), "unsupported GUI install state")
    # By place in the data home: the same one may have been called by another name then.
    home = next((path[:-len(INSTALL_FILE)] for path in value["files"] if path.endswith("/" + INSTALL_FILE)), None)
    require(home is not None and all(absolute(path).startswith(home) for path in value["files"]),
            "GUI install state names files outside its data home")
    value["files"] = {path[len(home):]: digest for path, digest in value["files"].items()}
    return value


def stop_trays(control, releases):
    """Stop the trays that run from the releases directory; notes for the user, never raises."""
    notes = []
    try:
        releases = os.path.realpath(releases)
        names = sorted(os.listdir(releases))
        binaries = [f"{releases}/{name}/bin/wallarium-tray" for name in names]
        for row in control.running(binaries):
            # Tray units of another installation are listed too.
            if row["binary"] in binaries:
                control.stop(row)
                notes.append(f"stopped the tray {row['unit'] or 'PID %d' % row['pid']}")
    except (PackageError, OSError) as error:
        notes.append(f"the tray was not stopped ({error}); quit it from its menu")
    return notes


def gui_uninstall(niri_autostart=False, dry_run=False, data_home=None, niri_config=None,
                  environ=None, out=sys.stdout, tray_control=None):
    locations = gui_locations(data_home, niri_config, environ)
    state = gui_state(locations["data_home"])
    recorded = state["files"] if state is not None else {}
    installed, links = [*gui_targets(), INSTALL_FILE], {}
    changes, notes = vanished_changes(locations["data_home"], recorded, installed)
    for name in installed:
        path, link = f"{locations['data_home']}/{name}", link_in_place(locations["data_home"], name)
        if link is not None:
            links[link] = f"left in place (a link, not written by gui-install): {link}"
            continue
        change = Change(path, None)
        if change.before is None:
            continue
        managed = recorded.get(name) == hashlib.sha256(change.before).hexdigest() or (
            path.endswith(".desktop") and (GUI_RELEASE_KEY + "=").encode() in change.before)
        if managed:
            changes.append(change)
        else:
            notes.append(f"left in place (not written by gui-install or changed since): {path}")
    notes.extend(links.values())
    niri = locations["niri_config"]
    if niri_autostart:
        require(os.path.lexists(niri), f"niri config not found: {niri}; nothing changed")
        change = Change(niri, None, label="niri", absent_ok=False)
        change.after = niri_edit(change.before, None)
        changes.append(change)
    elif os.path.lexists(niri):
        data, _ = read_small(os.path.realpath(niri), MAX_CONFIG, "niri config", absent=True)
        if data is not None and niri_current_tray(data) is not None:
            notes.append(f"niri autostart block kept; rerun with --niri-autostart to remove it ({niri})")
    state_path = locations["data_home"] + "/" + GUI_STATE
    if state is not None:
        changes.append(Change(state_path, None))
    notes.append("a running picker is not stopped; close its window")
    title = "gui-uninstall:"
    if dry_run:
        notes.append("running trays of this installation would be stopped")
        return run_gui(title, changes, notes, True, out)
    with install_lock(locations["data_home"], environ):
        if state is not None:
            for note in stop_trays(tray_control or TrayControl(environ), os.path.dirname(state["release"])):
                out.write(note + "\n")
        result = run_gui(title, changes, notes, False, out)
        remove_empty_folders(locations["data_home"], changes)
        return result


def main():
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import package_engine
    # Build-side commands; the installer copy in a release archive ships without them.
    builders = {}
    for module, command in (("package_release", "release-archive"), ("package_aur", "aur-bin-update")):
        try:
            builders[command] = __import__(module)
        except ModuleNotFoundError as error:
            if error.name != module:
                raise

    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    bundle = commands.add_parser("gui-bundle", help="add picker/tray binaries, data and notices to a release")
    bundle.add_argument("--release-dir", required=True, help="release directory to extend")
    bundle.add_argument("--target-dir", required=True, type=os.path.abspath,
                        help="cargo target/release with the two binaries")
    bundle.add_argument("--data-dir", type=os.path.abspath,
                        default=str(Path(__file__).resolve().parents[1] / "crates/wlr-gui/data"),
                        help="crates/wlr-gui/data of the checkout that built them")
    for command in ("gui-install", "gui-uninstall"):
        child = commands.add_parser(command, help=("install" if command == "gui-install" else "remove")
                                    + " launcher entries, icons, the Plasma wallpaper type, the GNOME Shell "
                                    "extension and (with --niri-autostart) the niri tray block")
        if command == "gui-install":
            child.add_argument("--release-dir", required=True, help="release with bin/wallarium-picker, bin/wallarium-tray")
        child.add_argument("--niri-autostart", action="store_true",
                           help="also edit the niri config (marked spawn-at-startup block of the tray)")
        if command == "gui-install":
            child.add_argument("--no-tray-restart", action="store_true",
                               help="leave the running tray alone (default: stop it and start this release's "
                                    "tray as a systemd user unit when tray autostart is allowed)")
            child.add_argument("--check", action="store_true",
                               help="change nothing and print only why this release could not be installed; "
                                    "unlike --dry-run, before engine-install has switched to it")
        child.add_argument("--dry-run", action="store_true", help="print the plan and change nothing")
        child.add_argument("--data-home", help="default $XDG_DATA_HOME or ~/.local/share")
        child.add_argument("--niri-config", help="default $XDG_CONFIG_HOME/niri/config.kdl")
        if command == "gui-install":
            service = child.add_mutually_exclusive_group()
            service.add_argument("--service-unit", default=DEFAULT_SERVICE_UNIT,
                                 help="systemd user unit of the manager written to install.json "
                                      f"(default {DEFAULT_SERVICE_UNIT})")
            service.add_argument("--no-service", action="store_true",
                                 help="record that the manager runs without a service (service_unit: null)")
            child.add_argument("--launcher", help="absolute path of the launcher the unit's Exec* point at "
                                                  "(default $HOME/.local/bin/" + DEFAULT_LAUNCHER_NAME + ")")
            child.add_argument("--engine", help="absolute path of the engine binary "
                                                "(default <release>/bin/wallarium when present)")
            child.add_argument("--cef-runtime", help="absolute CEF runtime directory for Web wallpapers, "
                                                     "written to install.json (default: kept from the "
                                                     "existing install.json, else omitted)")
            child.add_argument("--tray-autostart", choices=TRAY_AUTOSTART, default="auto",
                               help="auto (default): write tray autostart (--niri-autostart) only when "
                                    f"{SNI_WATCHER} is on the session bus; force: without checking; off: never")
    package_engine.add_parser(commands)
    for builder in builders.values():
        builder.add_parser(commands)
    args = parser.parse_args()
    if args.command == "engine-install":
        return package_engine.run(args)
    if args.command in builders:
        return builders[args.command].run(args)
    try:
        if args.command == "gui-bundle":
            result = gui_bundle(args.target_dir, args.release_dir, args.data_dir)
        else:
            options = {"niri_autostart": args.niri_autostart, "dry_run": args.dry_run, "data_home": args.data_home,
                       "niri_config": args.niri_config}
            if args.command == "gui-install":
                install = gui_check if args.check else gui_install
                result = install(args.release_dir, service_unit=None if args.no_service else args.service_unit,
                                 launcher=args.launcher, engine=args.engine, tray_autostart=args.tray_autostart,
                                 cef_runtime=args.cef_runtime, tray_restart=not args.no_tray_restart,
                                 **options)
                if args.check:
                    return 0
            else:
                result = gui_uninstall(**options)
        for step in result.get("advice", ()):
            print(step, file=sys.stderr)
        print(json.dumps(result, sort_keys=True))
        return 0
    except (PackageError, OSError, UnicodeError, RecursionError) as error:
        print(f"package: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
