"""Install or switch an engine release (decision `packaging/engine-install-first-install`).

Plan first. With an installed launcher, stop a running service before switching.
Without a launcher, require a stopped service for first install. Write the
launcher, unit and install.json and reload systemd. Start if the service was
running or --start was given, then check and report the new manager's readiness.
"""

import argparse
import contextlib
import json
import os
import re
import shutil
import socket
import stat
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import package as pkg  # noqa: E402  (shared file helpers; package.py dispatches here)
from package import PackageError, require  # noqa: E402

UNIT = "wallarium.service"
LAUNCHER = "wallarium-session"
LAUNCHER_TEMPLATE = "wallarium-session.in"
RELEASE_TEMPLATES = "share/systemd"
CHECKOUT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CHECKOUT_DIST = os.path.join(CHECKOUT, "dist/systemd")
ENGINE_BINARIES = ("wallarium", "wlr-cef-helper", "wlr-shader-worker", "wlr-script-worker", "wlr-video-hwdec")
GUI_BINARIES = ("wallarium-picker", "wallarium-tray")
RELEASE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,127}")
SET_ASIDE_NAME = re.compile(r"^.+\.old-v(?:-?[0-9]+|unknown)$")
MAX_TEXT = 64 << 10
MAX_JSON_FILE = 1 << 20
DEFAULT_WATCH = 45
# The control protocol the binaries of this checkout speak: wlr-control's PROTOCOL_VERSION, and the
# desired-state format they accept: its DESIRED_VERSION. Tools run from the checkout (tools/ next to
# crates/), so both are read from the source instead of literals that drift with every change;
# lazily, by the commands that talk to a manager, so --help and the GUI commands work without it.
PROTOCOL_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                            "crates/wlr-control/src/protocol")
PROTOCOL_SOURCE = os.path.join(PROTOCOL_DIR, "envelope.rs")
U32_CONSTANT = re.compile(r"^pub const ([A-Z][A-Z0-9_]*): u32 = (.*);$", re.M)
U32_EXPRESSION = re.compile(r"([0-9]{1,10})|([A-Z][A-Z0-9_]*)(?: \+ ([0-9]{1,10}))?")


def wlr_control_constant(name, sources):
    """Value of `pub const NAME: u32 = E;` defined exactly once in the wlr-control `sources`, where E
    is a decimal literal, another such constant, or another such constant `+` a literal; every
    value on the way is in 1..4294967295."""
    definitions = {}
    for source in sources:
        try:
            with open(source, encoding="utf-8") as stream:
                text = stream.read()
        except OSError as error:
            raise PackageError(f"control protocol: cannot read {source}: {error}") from error
        for constant, expression in U32_CONSTANT.findall(text):
            definitions.setdefault(constant, []).append((source, expression))

    def value(constant, chain):
        where = " <- ".join(chain + (constant,))
        require(constant not in chain, f"control protocol: {where}: constant refers to itself")
        found = definitions.get(constant, [])
        require(len(found) == 1, f"control protocol: {where}: expected one `pub const {constant}: u32 = ...;`"
                                 f" in {', '.join(sources)}, found {len(found)}")
        source, expression = found[0]
        parsed = U32_EXPRESSION.fullmatch(expression)
        require(parsed is not None,
                f"control protocol: {source}: {constant} = {expression}: expected N, CONSTANT or CONSTANT + N")
        literal, base, offset = parsed.groups()
        result = int(literal) if literal else value(base, chain + (constant,)) + int(offset or 0)
        require(1 <= result <= 0xFFFFFFFF, f"control protocol: {source}: {constant} must be in 1..4294967295: {result}")
        return result

    return value(name, ())


def wlr_control_protocol(source=PROTOCOL_SOURCE):
    """wlr-control's `PROTOCOL_VERSION`, the control protocol version, from its `envelope.rs`."""
    return wlr_control_constant("PROTOCOL_VERSION", [source])


def wlr_control_desired(directory=PROTOCOL_DIR):
    """wlr-control's `DESIRED_VERSION`, the desired-state format version `apply` accepts, from the
    protocol module (it is a chain of feature versions across several of its files)."""
    try:
        names = sorted(name for name in os.listdir(directory) if name.endswith(".rs"))
    except OSError as error:
        raise PackageError(f"control protocol: cannot list {directory}: {error}") from error
    return wlr_control_constant("DESIRED_VERSION", [os.path.join(directory, name) for name in names])


def release_protocol(release):
    """`control_protocol` of the release's release-info.json (written by release-archive, whose
    archives install without the source), or None when the release does not record it."""
    data, _ = read(release + "/release-info.json", "release-info.json")
    if data is None:
        return None
    info = pkg.decode(data)
    require(isinstance(info, dict), f"{release}/release-info.json: expected an object")
    if "control_protocol" not in info:
        return None
    protocol = info["control_protocol"]
    require(type(protocol) is int and 1 <= protocol <= 0xFFFFFFFF,
            f"{release}/release-info.json: control_protocol must be an integer in 1..4294967295: {protocol!r}")
    return protocol


HELLO_TIMEOUT = 5
STATUS_TIMEOUT = 4


def log(out, text):
    out.write(text + "\n")
    out.flush()


# ---------------------------------------------------------------- locations


def locations(environ, releases_dir=None):
    home = environ.get("HOME")
    require(home and home.startswith("/"), "HOME must be an absolute path")
    home = home.rstrip("/")

    def xdg(name, fallback):
        value = environ.get(name)
        return value.rstrip("/") if value and value.startswith("/") else home + fallback

    config, data = xdg("XDG_CONFIG_HOME", "/.config"), xdg("XDG_DATA_HOME", "/.local/share")
    install = data + "/" + pkg.INSTALL_FILE
    runtime = environ.get("XDG_RUNTIME_DIR")
    require(runtime and runtime.startswith("/"), "XDG_RUNTIME_DIR must be an absolute path")
    return {
        "home": home or "/",
        "launcher": home + "/.local/bin/" + LAUNCHER,
        "unit": config + "/systemd/user/" + UNIT,
        # The user's own; named to them and never opened here.
        "settings": config + "/wallarium/config.toml",
        "install": install,
        "pending": os.path.join(os.path.dirname(install), "engine-install-pending.json"),
        "store": runtime.rstrip("/") + "/wallarium/store",
        # What the service remembers on this machine: the --intent-dir of the launcher.
        "memory": home + "/.local/state/wallarium",
        "releases": pkg.absolute(releases_dir or home + "/.local/opt/wallarium/releases"),
    }


def read(path, label, absent=True, limit=MAX_JSON_FILE):
    return pkg.read_small(path, limit, label, absent=absent)


# ---------------------------------------------------------------- pure parts


def render_launcher(template, engine, unit=UNIT):
    """Substitute the engine and unit lines only; the template's comment that names both stays."""
    text = template.decode("utf-8")
    for name, value in (("engine", engine), ("unit", unit)):
        line = f"\n{name}='@{name.upper()}@'\n"
        require(text.count(line) == 1, f"launcher template must have one {line.strip()} line")
        require("'" not in value and "\n" not in value, f"unsupported character in {name}: {value!r}")
        text = text.replace(line, f"\n{name}='{value}'\n")
    return text.encode()


def release_workers(release, target_dir=None):
    """`workers` of the release: its helper binaries, or those `--from-target` will copy into it."""
    return {key: release + "/" + rel for key, rel in pkg.INSTALL_WORKERS.items()
            if os.path.isfile(release + "/" + rel)
            or (target_dir is not None and os.path.isfile(target_dir + "/" + os.path.basename(rel)))}


# ---------------------------------------------------------------- systemctl and readiness


class Systemd:
    def __init__(self, systemctl):
        self.systemctl = systemctl

    def run(self, *arguments, check=True, timeout=90):
        command = [self.systemctl, "--user", *arguments]
        result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
        if check and result.returncode != 0:
            raise PackageError(f"{' '.join(command)} failed ({result.returncode}): {result.stderr.strip()[-400:]}")
        return result

    def start(self, launcher, environ):
        """The start of a login, through the launcher: it hands over the session of `environ`, if it has one."""
        environ = {**environ, "PATH": f"{os.path.dirname(self.systemctl)}:{environ.get('PATH', os.defpath)}"}
        return subprocess.run([launcher, "start"], capture_output=True, text=True, timeout=90, env=environ)

    def active(self):
        return self.run("is-active", UNIT, check=False).stdout.strip()

    def show(self, prop, timeout=90):
        return self.run("show", "-p", prop, "--value", UNIT, check=False, timeout=timeout).stdout.strip()


def hello(store, protocol, timeout=HELLO_TIMEOUT):
    """Send an installer hello and return the first line from the control socket."""
    request = json.dumps({"hello": {"protocol": protocol, "client": "engine-install"}}) + "\n"
    deadline = time.monotonic() + timeout
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(timeout)
        connection.connect(os.path.join(store, "manager.sock"))
        connection.settimeout(max(0, deadline - time.monotonic()))
        connection.sendall(request.encode("utf-8"))
        reply = bytearray()
        while len(reply) < MAX_TEXT:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("control hello timed out")
            connection.settimeout(remaining)
            chunk = connection.recv(min(4096, MAX_TEXT - len(reply)))
            if not chunk:
                break
            line, newline, _ = chunk.partition(b"\n")
            reply.extend(line)
            if newline:
                return reply.decode("utf-8", errors="replace")
    raise PackageError(f"control hello returned no complete line: {bytes(reply[:400])!r}")


def engine_status(engine, store, timeout=STATUS_TIMEOUT):
    """Read the JSON reply from the new engine's manager status command."""
    result = subprocess.run([engine, "manager", "status", "--state-dir", store],
                            capture_output=True, timeout=timeout)
    require(result.returncode == 0, f"exit {result.returncode}; reply: "
            f"{(result.stderr or result.stdout)[-400:].decode('utf-8', errors='replace').strip()!r}")
    try:
        return json.loads(result.stdout)
    except (ValueError, RecursionError) as error:
        raise PackageError(f"invalid JSON reply: {result.stdout[:400]!r}") from error


def status_problem(value):
    """Why this status is not that of a working manager; None when it is. Wallpapers do not count."""
    if not (isinstance(value, dict) and value.get("type") == "status"
            and isinstance(value.get("outputs"), list)):
        return f"expected a typed status with an outputs list, received {repr(value)[:400]}"
    diagnostics = value.get("diagnostics")
    recovery = diagnostics.get("service_recovery") if isinstance(diagnostics, dict) else None
    if not (isinstance(recovery, dict) and recovery.get("automatic_supported") is True):
        return "service_recovery.automatic_supported is not true"
    for output in value["outputs"]:
        if not (isinstance(output, dict) and isinstance(output.get("name"), str)
                and isinstance(output.get("stage"), str) and isinstance(output.get("connected"), bool)
                and isinstance(output.get("enabled"), bool) and "desired" in output):
            return "invalid output in typed manager status"
    return None


def failure_text(problem):
    """The first line of a problem {"code", "message"} of the manager status; the journal has the rest."""
    lines = (problem.get("message") or "").strip().splitlines()
    return lines[0] if lines else str(problem.get("code"))


def wallpaper_report(value):
    """(warnings, advice, starting) of a valid status: what the user reads about wallpapers that are not shown.

    Only enabled wallpapers of connected monitors count. `starting` tells that one may still appear by
    itself; the others have failed for good.
    """
    warnings, gone, failed, recover, starting, common = [], [], [], [], False, False
    last_error = value.get("last_error") or {}
    start_error = last_error if last_error.get("code") in ("restore-failed", "launch-failed") else None
    wanted = [output for output in value["outputs"]
              if output["connected"] and output["enabled"] and output["desired"]]
    for output in wanted:
        stage, name = output["stage"], output["name"]
        if stage == "active":
            continue
        line = f"{name}: {output['desired'].get('project')}"
        problem = output.get("recovery") or output.get("last_failure")
        ended = stage in ("stopped", "failed", "recovery-required") and not output.get("transition")
        if ended and problem:
            warnings.append(f"{line}: {failure_text(problem)}")
            if stage == "recovery-required":
                recover.append(name)
            elif problem.get("code") == "restore-failed":
                gone.append(name)
            else:
                failed.append(name)
        elif ended and start_error:
            common = True
        else:
            starting = True
            warnings.append(f"{line}: still {stage}")
    if common:
        # The manager gives one error for the whole start; it does not tell which monitor it is about.
        warnings.append(f"the saved wallpapers were not started: {failure_text(start_error)}")
    if not warnings:
        return [], [], False
    advice = []
    if recover:
        outputs = "".join(f" --output {name}" for name in recover)
        advice.append('Once the cause is gone, press "Recover" on the Monitors page of Wallarium or run: '
                      f"wallarium manager recover{outputs}")
    if common:
        advice.append("Choose the wallpapers again on the Monitors page of Wallarium.")
    works = starting or any(output["stage"] == "active" for output in wanted)
    # When nothing is shown, another wallpaper helps only where the saved one itself is the cause.
    for name in sorted(gone + failed if works else gone):
        advice.append(f"{name}: choose another wallpaper in Wallarium, or start this one again on the Monitors page "
                      "once the cause is gone.")
    if not works:
        warnings.insert(0, "the service works, but no wallpaper starts")
        advice.append(f"See: journalctl --user -u {UNIT} -b")
    return warnings, advice, starting


def wait_for_manager(systemd, engine, store, protocol, seconds, sleep, proc, status, read_hello):
    """Wait for the new manager and then for its wallpapers: (pid, outputs, (warnings, advice), reason).

    The release is up when its manager works. A wallpaper that does not start is a warning, and one
    that has failed for good is not waited for. `reason` tells why the manager is not up.
    """
    deadline = time.monotonic() + seconds

    def timeout(limit=90):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("wait budget exhausted")
        return min(limit, remaining)

    reason = "unit state: wait budget exhausted"
    ready = None
    while time.monotonic() < deadline:
        condition = "unit state"
        try:
            state = systemd.show("ActiveState", timeout())
            if state in ("failed", "inactive"):
                return None, None, ([], []), f"unit is {state}"
            require(state == "active", f"expected active, received {state!r}")

            condition = "main process"
            pid = systemd.show("MainPID", timeout())
            require(re.fullmatch(r"[1-9][0-9]*", pid) is not None, f"invalid MainPID {pid!r}")
            exe = os.path.join(proc, pid, "exe")
            try:
                matches = os.path.samefile(exe, engine)
            except OSError as error:
                raise PackageError(f"cannot identify MainPID {pid} at {exe}: {error}") from error
            if not matches:
                raise PackageError(f"{pid} runs {os.readlink(exe)}, expected {engine}")

            condition = "control protocol"
            reply = (hello(store, protocol, timeout(HELLO_TIMEOUT)) if read_hello is None
                     else read_hello(store))
            try:
                response = json.loads(reply)
            except (ValueError, RecursionError):
                response = None
            greeting = response.get("hello") if isinstance(response, dict) else None
            version = greeting.get("protocol") if isinstance(greeting, dict) else None
            require(type(version) is int and version == protocol,
                    f"expected hello protocol {protocol}, received {reply[:400]!r}")

            condition = "manager status"
            value = (engine_status(engine, store, timeout(STATUS_TIMEOUT)) if status is None
                     else status(engine, store))
            problem = status_problem(value)
            require(problem is None, problem)

            # The same process must still be active after both replies.
            condition = "unit state"
            state = systemd.show("ActiveState", timeout())
            if state in ("failed", "inactive"):
                return None, None, ([], []), f"unit is {state}"
            require(state == "active", f"expected active, received {state!r}")
            condition = "main process"
            current_pid = systemd.show("MainPID", timeout())
            require(current_pid == pid and os.path.samefile(exe, engine),
                    f"main process changed during readiness checks (MainPID {current_pid!r})")
            warnings, advice, starting = wallpaper_report(value)
            ready = int(pid), value["outputs"], (warnings, advice), None
            if not starting:
                return ready
        except (PackageError, OSError, subprocess.TimeoutExpired) as error:
            reason = f"{condition}: {error}"
            # A check cut short by the end of the budget says nothing about a manager that worked.
            if time.monotonic() < deadline:
                ready = None

        remaining = deadline - time.monotonic()
        if remaining > 0:
            sleep(min(1, remaining))
    return ready or (None, None, ([], []), reason)


# ---------------------------------------------------------------- release


def check_release(release):
    require(os.path.isdir(release) and not os.path.islink(release), f"release directory missing: {release}")
    for name in ENGINE_BINARIES:
        pkg.check_elf(release + "/bin/" + name, "release binary")


def cef_version(checkout):
    """The CEF release the engine of this checkout works with, as its install.sh names it.

    A release records it, and a later install.sh keeps that runtime while the release stays.
    """
    script, _ = read(os.path.join(checkout, "packaging/linux/install.sh"), "install.sh", absent=False)
    found = re.findall(r"^CEF_VERSION=([0-9.]+)$", script.decode("utf-8"), re.M)
    require(len(found) == 1, "packaging/linux/install.sh: expected one CEF_VERSION= line")
    return found[0]


def assemble_release(target_dir, release, licenses_from, out, templates):
    """Copy binaries from target/release and systemd templates into a new release."""
    require(not os.path.lexists(release), f"release already exists (releases are immutable): {release}")
    names = [*ENGINE_BINARIES, *[name for name in GUI_BINARIES if os.path.exists(target_dir + "/" + name)]]
    digests = {}
    for name in names:
        pkg.check_elf(target_dir + "/" + name, "built binary")
        pkg.check_ffmpeg_linkage(target_dir + "/" + name, name, "built binary")
        digests[name] = pkg.file_digest(target_dir + "/" + name, "built binary")
    staging = release + ".partial"
    require(not os.path.lexists(staging), f"leftover partial release: {staging}")
    os.makedirs(staging + "/bin", mode=0o755)
    for name in names:
        pkg.copy_file(target_dir + "/" + name, staging + "/bin/" + name, 0o755, digests[name])
    os.makedirs(staging + "/" + RELEASE_TEMPLATES, mode=0o755)
    for name, data in templates.items():
        pkg.atomic_write(f"{staging}/{RELEASE_TEMPLATES}/{name}", data, 0o644)
    if licenses_from and os.path.isdir(licenses_from + "/licenses"):
        shutil.copytree(licenses_from + "/licenses", staging + "/licenses", symlinks=False)
    info = {"release": os.path.basename(release), "cef": cef_version(CHECKOUT),
            "assembled": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "sha256": digests}
    pkg.atomic_write(staging + "/release-info.json", pkg.encode(info), 0o644)
    os.rename(staging, release)
    log(out, f"assembled release {release} ({len(names)} binaries)")


# ---------------------------------------------------------------- install


def read_pending_install(path):
    try:
        data, _ = read(path, "pending engine install receipt", limit=MAX_TEXT)
        if data is None:
            return None
        receipt = pkg.decode(data)
        pkg.fields(receipt, ("version", "release", "start"), "receipt")
        require(type(receipt["version"]) is int and receipt["version"] == 2, "expected version 2")
        release = pkg.absolute(receipt["release"])
        require(RELEASE_ID.fullmatch(os.path.basename(release)) is not None, "invalid release name")
        require(type(receipt["start"]) is bool, "start must be a boolean")
        return receipt
    except (PackageError, OSError) as error:
        raise PackageError(f"invalid pending engine install receipt {path}: {error}; remove it by hand") from error


def plan(loc, release, out, cef_runtime=None, target_dir=None, *, interrupted=None):
    """Everything engine-install would write, computed without changing anything. `interrupted` is the release
    whose install did not reach its end."""
    first_install = not os.path.lexists(loc["launcher"])
    old_launcher, old_release = None, None
    old_engine = "none (first install)"
    if not first_install:
        old_launcher, _ = read(loc["launcher"], "launcher", absent=False, limit=MAX_TEXT)
        old_engine = pkg.launcher_engine(old_launcher)
        old_release = os.path.dirname(os.path.dirname(old_engine))
        releases = os.path.dirname(release)
        require(os.path.dirname(old_release) == releases,
                f"old release {old_release} is not in {releases}; pass --release-dir inside the same releases directory")
    old_unit, _ = read(loc["unit"], "unit", limit=MAX_TEXT)
    templates_dir = CHECKOUT_DIST if target_dir is not None else release + "/" + RELEASE_TEMPLATES
    if target_dir is None:
        require(all(os.path.isfile(templates_dir + "/" + name) for name in (LAUNCHER_TEMPLATE, UNIT)),
                f"{release} lacks one or both templates in {RELEASE_TEMPLATES} and cannot be installed — "
                "build a new one with --from-target")
    templates = {name: read(templates_dir + "/" + name, "systemd template", absent=False, limit=MAX_TEXT)[0]
                 for name in (LAUNCHER_TEMPLATE, UNIT)}
    engine = release + "/bin/wallarium"
    install, install_mode = read(loc["install"], "install.json")
    if cef_runtime is None:
        cef_runtime = pkg.cef_runtime_from_record(install)
    record = pkg.install_record(UNIT, loc["launcher"], engine, release_workers(release, target_dir), cef_runtime)
    files = [
        (loc["launcher"], old_launcher, render_launcher(templates[LAUNCHER_TEMPLATE], engine), 0o700),
        (loc["unit"], old_unit, templates[UNIT], 0o644),
        (loc["install"], install, record, install_mode or 0o600),
    ]
    same_release = old_release == release
    if same_release and interrupted is None and all(before == after for _, before, after, _ in files):
        log(out, f"engine-install {release}: already the installed release")
        return old_release, engine, templates, files
    lines = [f"engine-install {release}:",
             f"  old engine  {old_engine}",
             f"  new engine  {engine}",
             f"  templates   {templates_dir}"]
    for path, before, after, _ in files:
        kind = "create" if before is None else "replace"
        if not first_install and after == before:
            kind = "unchanged"
        lines.append(f"  {kind:<9} {path}")
    if first_install:
        lines.append("  order: files above -> daemon-reload -> start (only with --start) -> check manager")
    else:
        lines.append(f"  order: systemctl --user stop {UNIT} (old launcher) -> files above"
                     " -> daemon-reload -> start (if previously running or with --start) -> check manager")
    lines.append("What the service remembers in the format of another version is set aside as *.old-v<N>; "
                 f"your settings, {loc['settings']}, stay as they are.")
    if interrupted == release:
        lines.append(f"note: completing an interrupted install of {release}")
    elif interrupted is not None:
        lines.append(f"note: replacing an interrupted install of {interrupted}")
    elif same_release:
        lines.append(f"note: updating installation files for {release}")
    if install is None:
        lines.append(f"note: no install.json (gui-install not run); created for {UNIT} with the workers")
    log(out, "\n".join(lines))
    return old_release, engine, templates, files


def set_aside_files(loc):
    """The paths and inodes of regular set-aside files in the directories the service writes for itself."""
    files = set()
    directories = (loc["memory"], loc["store"])
    for directory in directories:
        try:
            entries = os.scandir(directory)
        except (FileNotFoundError, NotADirectoryError):
            continue
        with entries:
            for entry in entries:
                if not SET_ASIDE_NAME.fullmatch(entry.name):
                    continue
                try:
                    info = entry.stat(follow_symlinks=False)
                except FileNotFoundError:
                    continue
                if stat.S_ISREG(info.st_mode):
                    files.add((entry.path, info.st_ino))
    return files


def remove_old_store(home, out):
    """Discard the old on-disk Store without traversing symlinks under HOME."""
    name = "wallarium-store"
    with contextlib.ExitStack() as opened:
        try:
            directory = os.open(home, pkg.DIR_FLAGS)
            opened.callback(os.close, directory)
            for component in (".local", "state"):
                directory = os.open(component, pkg.DIR_FLAGS, dir_fd=directory)
                opened.callback(os.close, directory)
            info = os.stat(name, dir_fd=directory, follow_symlinks=False)
        except (FileNotFoundError, NotADirectoryError):
            return
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid():
            return
        # Anchor the symlink-safe recursive removal to the open parent directory.
        # Best effort: the old Store is no longer read, so a leftover must not
        # stop an install that has already stopped the service.
        try:
            shutil.rmtree(f"/proc/self/fd/{directory}/{name}")
        except OSError as error:
            log(out, f"warning: old on-disk store {os.path.join(home, '.local/state', name)} "
                     f"not fully removed ({error}); it is no longer used and can be deleted by hand")
            return
    log(out, f"removed old on-disk store {os.path.join(home, '.local/state', name)}")


def install(release, environ=None, systemctl=None, watch=DEFAULT_WATCH, dry_run=False,
            target_dir=None, releases_dir=None, status=None,
            out=sys.stdout, sleep=time.sleep, cef_runtime=None, proc="/proc", hello=None, *, start=False):
    environ = os.environ if environ is None else environ
    loc = locations(environ, releases_dir)
    release = pkg.absolute(release if "/" in release else loc["releases"] + "/" + release)
    require(RELEASE_ID.fullmatch(os.path.basename(release)) is not None, f"bad release name: {release}")
    require(os.path.dirname(release) == loc["releases"],
            f"release must be in {loc['releases']} (or pass --releases-dir)")
    locked = (contextlib.nullcontext() if dry_run
              else pkg.install_lock(loc["install"].removesuffix("/" + pkg.INSTALL_FILE), environ))
    with locked:
        return install_locked(loc, release, environ, systemctl, watch, dry_run, target_dir, status, out, sleep,
                              cef_runtime, proc, hello, start)


def install_locked(loc, release, environ, systemctl, watch, dry_run, target_dir, status, out, sleep, cef_runtime,
                   proc, hello, start):
    """`install` while no other one runs: a receipt that is there now was left by one that did not reach its end."""
    pending_path = loc["pending"]
    pending = read_pending_install(pending_path)
    completing = pending is not None
    interrupted = pending["release"] if completing else None
    if interrupted == release:
        # A receipt is written only after the release has been assembled.
        target_dir = None
    systemctl = systemctl or shutil.which("systemctl", path=environ.get("PATH"))
    require(systemctl and systemctl.startswith("/"), "systemctl not found")
    protocol = release_protocol(release) if target_dir is None else None
    if protocol is None:
        protocol = wlr_control_protocol(PROTOCOL_SOURCE)
    if target_dir is None:
        check_release(release)
    else:
        require(not os.path.lexists(release), f"release already exists: {release}")
        for name in ENGINE_BINARIES:
            pkg.check_elf(target_dir + "/" + name, "built binary")
    systemd = Systemd(systemctl)
    old_release, engine, templates, files = plan(loc, release, out, cef_runtime, target_dir, interrupted=interrupted)
    first_install = old_release is None
    if first_install:
        state = systemd.active()
        require(state in ("inactive", "failed", ""),
                f"{UNIT} is running without a launcher (state {state}); the installer cannot stop it. "
                f"Run systemctl --user stop {UNIT} by hand, then retry")
    if dry_run:
        log(out, "dry-run: nothing changed")
        return {"status": "dry-run", "release": release}
    if target_dir is not None:
        assemble_release(target_dir, release, old_release, out, templates)

    # "activating" is a service that systemd keeps restarting: it has to be stopped as well.
    state = systemd.active()
    active = not first_install and state not in ("inactive", "failed", "")
    if old_release == release and not completing and all(before == after for _, before, after, _ in files):
        if not active and not start:
            return {"status": "already-installed", "release": release}
        if state == "active":
            pid, outputs, (warnings, advice), reason = wait_for_manager(
                systemd, engine, loc["store"], protocol, watch, sleep, proc, status, hello)
            if reason is None:
                return {"status": "already-installed", "release": release, "pid": pid, "outputs": outputs,
                        "warnings": warnings, "advice": advice}
            log(out, f"the running service does not work: {reason}; starting it anew")
    if interrupted != release:
        # Every file of the installation is written anew, so what an interrupted one left does not matter. What it
        # was to do at its end does: it has stopped a service that was running, or was asked to start it.
        wanted = active or start or (completing and pending["start"])
        pending = {"version": 2, "release": release, "start": wanted}
        os.makedirs(os.path.dirname(pending_path), mode=0o700, exist_ok=True)
        pkg.atomic_write(pending_path, pkg.encode(pending), 0o600)

    if pending["start"] and not active and not start:
        log(out, f"note: {UNIT} is started at the end: it was running before the interrupted install, "
                 "or that one was asked to start it")
    result = switch_release(loc, release, engine, files, systemd, out, watch, sleep, proc, status, hello,
                            environ=environ, protocol=protocol, active=active, first_install=first_install,
                            completing=completing, start=pending["start"])
    os.unlink(pending_path)
    return result


def switch_release(loc, release, engine, files, systemd, out, watch, sleep, proc, status, hello,
                   *, environ, protocol, active, first_install, completing, start):
    if active:
        log(out, f"stopping {UNIT} (old launcher)")
        systemd.run("stop", UNIT, check=False)
        state, result = systemd.active(), systemd.show("Result")
        if state not in ("inactive", "failed"):
            reason = f"{UNIT} did not stop (state {state}, result {result}); nothing switched"
            log(out, f"aborted: {reason}")
            return {"status": "aborted", "release": release, "reason": reason}
        if result not in ("success", ""):
            # The manager refuses an orderly stop when it cannot prove its cleanup; before 0.1.0 also while
            # a wallpaper needed recovery. systemd has ended every process of the unit all the same, so
            # the old release is out of the way.
            log(out, f"note: the old release did not stop cleanly (result {result}); it is stopped, going on")
    before = set_aside_files(loc)
    # Check for an external start before replacing the installation files (audit C5).
    state = systemd.active()
    stopped_states = ("inactive", "failed")
    if (first_install or completing) and not active:
        # The first daemon-reload may still be pending even if the launcher was written.
        stopped_states += ("",)
    if state not in stopped_states:
        reason = f"service started by someone else during the switch (state {state}); nothing switched"
        log(out, f"aborted: {reason}")
        return {"status": "aborted", "release": release, "reason": reason}
    remove_old_store(loc["home"], out)
    for path, before_data, data, mode in files:
        if not first_install and before_data == data:
            continue
        os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
        pkg.atomic_write(path, data, mode)
        log(out, f"wrote {path}")
    systemd.run("daemon-reload")
    if not start:
        log(out, f"{UNIT} installed without starting it. Start it from your session: {loc['launcher']} start")
        return {"status": "installed-not-started", "release": release}

    try:
        systemd.run("reset-failed", UNIT, check=False)
        started = systemd.start(loc["launcher"], environ)
    except (OSError, subprocess.TimeoutExpired) as error:
        reason = f"starting the service: {error}"
    else:
        # A start that worked and left nothing running found no desktop session: systemd skipped it, or
        # the display it was given is gone and the service left.
        if started.returncode == 0 and systemd.active() in ("inactive", "deactivating"):
            log(out, f"{UNIT} is installed. There is no desktop session for it now; it starts at login, "
                     f"with: {loc['launcher']} start")
            return {"status": "installed-starts-at-login", "release": release}
        pid, outputs, (warnings, advice), reason = wait_for_manager(
            systemd, engine, loc["store"], protocol, watch, sleep, proc, status, hello)
        if reason is not None and started.returncode != 0:
            reason += f"; the start exited with {started.returncode}: {started.stderr.strip()[-400:]}"
    if reason is not None:
        log(out, f"the new release did not come up: {reason}; nothing was rolled back. "
                 f"See: journalctl --user -u {UNIT} -b")
        return {"status": "not-up", "release": release, "reason": reason}

    set_aside = sorted(path for path, _ in set_aside_files(loc) - before)
    log(out, f"manager active (pid {pid}, {engine})")
    log(out, f"control protocol {protocol}")
    if outputs:
        log(out, "outputs:")
        for output in outputs:
            log(out, f"  {output.get('name')}: {output.get('stage')}" if isinstance(output, dict)
                else f"  {output!r}")
    else:
        log(out, "outputs: none")
    if set_aside:
        log(out, "set aside:")
        for path in set_aside:
            log(out, f"  {path}")
    else:
        log(out, "set aside: none")
    return {"status": "installed", "release": release, "pid": pid, "engine": engine,
            "control_protocol": protocol, "outputs": outputs, "warnings": warnings, "advice": advice,
            "set_aside": set_aside}


# ---------------------------------------------------------------- CLI


def add_parser(commands):
    description = "install or switch the engine service to a new release"
    child = commands.add_parser("engine-install", help=description, description=description)
    child.add_argument("--release-dir", required=True,
                       help="release directory (or its name) in the releases directory")
    child.add_argument("--from-target", type=os.path.abspath,
                       help="cargo target/release to assemble the release from "
                            "(the release directory must not exist yet)")
    child.add_argument("--releases-dir", help="default ~/.local/opt/wallarium/releases")
    child.add_argument("--systemctl", help="systemctl binary (default: from PATH)")
    child.add_argument("--watch", type=int, default=DEFAULT_WATCH,
                       help=f"seconds to wait for the new manager to come up (default {DEFAULT_WATCH})")
    child.add_argument("--cef-runtime", help="absolute CEF runtime directory written to install.json "
                                             "(default: kept from install.json)")
    child.add_argument("--start", action="store_true", help="start the service even if it was stopped or absent")
    child.add_argument("--dry-run", action="store_true", help="print the plan and change nothing")


def run(args):
    try:
        require(1 <= args.watch <= 600, "--watch must be 1..600 seconds")
        result = install(args.release_dir, systemctl=args.systemctl,
                         watch=args.watch, dry_run=args.dry_run,
                         target_dir=args.from_target,
                         releases_dir=args.releases_dir,
                         cef_runtime=args.cef_runtime, start=args.start)
    except (PackageError, OSError, UnicodeError, subprocess.TimeoutExpired) as error:
        print(f"package: {error}", file=sys.stderr)
        return 1
    for warning in result.get("warnings", ()):
        print(f"warning: {warning}", file=sys.stderr)
    for step in result.get("advice", ()):
        print(step, file=sys.stderr)
    print(json.dumps(result, sort_keys=True))
    return 0 if result["status"] in ("installed", "already-installed", "dry-run", "installed-not-started",
                                    "installed-starts-at-login") else 3


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    add_parser(parser.add_subparsers(dest="command", required=True))
    return run(parser.parse_args(argv))


if __name__ == "__main__":
    sys.exit(main())
