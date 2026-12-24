"""Isolated delegated manager unit for probes on a headless KWin.

`Unit` runs this build's manager as a transient `systemd --user` service
`<tag>.service` through the release launcher grammar (`ExecStart=<launcher>
serve`, `ExecStop=<launcher> stop`, Delegate=yes, DelegateSubgroup=manager), so
the manager admits it as a service (decision `groups/service-attestation-by-contract`).
Its HOME, every XDG directory and its runtime directory are private to a
temporary tree; its Wayland display is a headless KWin (`headless_kwin`) in
that runtime directory. Every other name of `headless_kwin.LIVE_ENDPOINTS` is removed from
the unit with `UnsetEnvironment=` (the user manager's environment would otherwise leak in; an
empty value is not the same as unset for libwayland and D-Bus): no other compositor socket,
no desktop identity (XDG_CURRENT_DESKTOP, KDE_SESSION_VERSION) and no session bus address, so
the probe's manager picks no layout source of the live desktop. Its
`install.json` names this unit, the launcher, the engine and the workers. The
installed service, its Store, its settings and the user's compositor are never
touched; the probe stops only its own unit and its own KWin.

The settings file of the unit is `config.toml` in its private XDG_CONFIG_HOME
(`Unit.settings`). A probe asks for wallpapers with `manager change`.

The status readers take the control protocol v1 wire status: stages by
output, the display process of an output, its recovery fault and, from the
unstable diagnostics, the PID of a Shared process root.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

import headless_kwin
import package
import package_engine

ROOT = Path(__file__).resolve().parent.parent
LAUNCHER_TEMPLATE = ROOT / "dist/systemd" / package_engine.LAUNCHER_TEMPLATE
SCENE_WORKERS = {"shader": "wlr-shader-worker", "script": "wlr-script-worker"}
# Properties of a unit that runs once: no restart, a bounded start and stop.
ONE_SHOT = (("Type", "exec"), ("KillMode", "control-group"), ("Restart", "no"),
            ("UMask", "0077"), ("TimeoutStartSec", "45"), ("TimeoutStopSec", "15"))
# The delegation every probe unit has: the manager runs in the `manager` subgroup.
DELEGATION = (("Delegate", "yes"), ("DelegateSubgroup", "manager"))


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def run(*args, check=True, env=None):
    return subprocess.run([str(arg) for arg in args], check=check, capture_output=True,
                          text=True, env=env)


def wait(predicate, timeout, what, interval=0.2):
    """The first truthy value of `predicate` within `timeout` seconds."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(interval)
    raise SystemExit(f"FAIL: timed out waiting for {what}")


def add_arguments(parser):
    """The options every probe on a `Unit` takes."""
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    parser.add_argument("--bin-dir", default=str(target / "debug"))
    parser.add_argument("--project", default=str(ROOT / "fixtures/scenes/layered-anchors"))
    parser.add_argument("--active-timeout", type=float, default=120)
    parser.add_argument("--out", help="directory for report.json and journal.txt "
                                      "(default: the temporary tree)")
    parser.add_argument("--keep", action="store_true", help="keep the temporary tree")


def scene_workers(bins):
    """`workers` of install.json for Scene: the helper binaries in `bins`."""
    return {role: Path(bins) / name for role, name in SCENE_WORKERS.items()}


def render_launcher(engine, unit):
    """The release launcher for `engine` and `unit`."""
    return package_engine.render_launcher(LAUNCHER_TEMPLATE.read_bytes(), str(engine), unit).decode()


def showing(project, outputs, fps=30):
    """The change that shows `project` on every one of `outputs`."""
    return {"monitors": [{"outputs": list(outputs), "set": {"wallpaper": str(project), "fps": fps}}]}


def systemd_run_args(unit, launcher, environment, properties):
    """`systemd-run` arguments of the probe unit; the launcher contract and the
    delegation are fixed, `properties` may not override them."""
    fixed = dict(DELEGATION) | {"ExecStop": f"{launcher} stop",
                                "UnsetEnvironment": " ".join(UNSET)}
    for key, value in properties:
        require(fixed.get(key, value) == value, f"probe unit property {key}={value} is fixed")
    args = ["systemd-run", "--user", f"--unit={unit}", "--quiet"]
    for key, value in [*properties, *fixed.items()]:
        args += ["-p", f"{key}={value}"]
    args += [f"--setenv={name}={value}" for name, value in environment.items()]
    return args + [str(launcher), "serve"]


# Live endpoints the probe unit does not inherit from the user manager (`UnsetEnvironment=`).
UNSET = tuple(name for name in headless_kwin.LIVE_ENDPOINTS if name != "WAYLAND_DISPLAY")


def unit_environment(home, xdg, socket):
    """Environment set in the probe unit: private HOME and XDG and the headless
    KWin as its display; the other live endpoints are `UNSET`."""
    return {"HOME": str(home)} | dict(xdg) | {"WAYLAND_DISPLAY": socket}


# ---------------------------------------------------------------- wire status readers


def stages(status):
    """Output name -> wire stage (`active`, `waiting-for-output`, ...); empty without status."""
    return {row["name"]: row["stage"] for row in (status or {}).get("outputs", [])}


def output(status, name):
    return next((row for row in (status or {}).get("outputs", []) if row["name"] == name), None)


def process(status, name):
    """The display process of output `name` (`kind`, `id`, `peers`, `restart`), or None."""
    row = output(status, name)
    return row.get("process") if row else None


def knows(status, change):
    """Whether the manager has seen every monitor `change` names: it refuses the others."""
    named = {name for entry in change.get("monitors", []) for name in entry["outputs"]}
    return named <= stages(status).keys()


def recovery_message(status, name):
    """The text of the recovery fault of output `name`, or None."""
    row = output(status, name)
    recovery = row.get("recovery") if row else None
    return recovery.get("message") or recovery["code"] if recovery else None


def root_pid(status, name):
    """PID of the running Shared process root that shows output `name`: the
    diagnostics group of the output's generation, or None while none runs."""
    row = output(status, name)
    generation = row.get("generation") if row else None
    groups = ((status or {}).get("diagnostics") or {}).get("groups") or []
    group = next((group for group in groups if generation is not None
                  and group.get("generation") == generation and group.get("pid")), None)
    return int(group["pid"]) if group else None


def worker_pid(status, name):
    """PID of the separate process that holds output `name`, from the diagnostics, or None."""
    rows = ((status or {}).get("diagnostics") or {}).get("outputs") or []
    row = next((row for row in rows if row.get("output") == name), None)
    return int(row["worker"]["pid"]) if row and row.get("worker") else None


def service_recovery(status):
    return status["diagnostics"]["service_recovery"]


# ---------------------------------------------------------------- the unit


class Unit:
    """A probe's own manager unit, KWin and temporary tree; a context manager
    that tears down only what it started."""

    def __init__(self, options, tag, *, launcher=render_launcher, workers=None,
                 cef_runtime=None, outputs=2, size=(640, 360)):
        """`launcher(engine, unit)` is the launcher text; `workers` and
        `cef_runtime` go to install.json (default: the Scene workers in `--bin-dir`);
        `outputs` virtual outputs of `size` (width, height) in the headless KWin."""
        bins = Path(options.bin_dir).resolve()
        self.engine = bins / "wallarium"
        self.workers = scene_workers(bins) if workers is None else workers
        for path in (self.engine, *self.workers.values()):
            require(Path(path).is_file(), f"missing {path}")
        self.options = options
        self.tag = tag
        self.name = f"{tag}.service"
        self.cef_runtime = cef_runtime
        self.launcher_text = launcher(self.engine, self.name)
        self.kwin = None
        self.outputs = outputs
        self.size = size
        self.report = {"unit": self.name, "project": str(Path(options.project).resolve()),
                       "bin_dir": str(bins)}

    def __enter__(self):
        self.began = time.time()
        # Short: worker sockets live under the runtime Store inside this tree.
        self.temp = Path(tempfile.mkdtemp(prefix="wlr-probe-"))
        try:
            self.out = Path(self.options.out).resolve() if self.options.out else self.temp
            self.out.mkdir(parents=True, exist_ok=True)
            self.home = self.temp / "home"
            (self.home / "bin").mkdir(parents=True, mode=0o700)
            self.launcher = self.home / "bin/wallarium-session"
            self.launcher.write_text(self.launcher_text)
            self.launcher.chmod(0o700)
            self.socket, self.xdg, self.kwin = headless_kwin.start(
                self.temp, self.tag, outputs=self.outputs, width=self.size[0], height=self.size[1])
            install = Path(self.xdg["XDG_DATA_HOME"]) / "wallarium/install.json"
            install.parent.mkdir(mode=0o700)
            install.write_bytes(package.install_record(
                self.name, self.launcher, self.engine, self.workers, self.cef_runtime))
            self.state = Path(self.xdg["XDG_RUNTIME_DIR"]) / "wallarium/store"
            self.settings = Path(self.xdg["XDG_CONFIG_HOME"]) / "wallarium/config.toml"
            self.environment = unit_environment(self.home, self.xdg, self.socket)
            self.client_env = {key: value for key, value in os.environ.items()
                               if key not in headless_kwin.LIVE_ENDPOINTS
                               and key != "MANAGERPID"} | self.xdg | {"HOME": str(self.home)}
            headless_kwin.wait_socket(self.socket, self.xdg, self.kwin)
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *exc):
        run("systemctl", "--user", "stop", self.name, check=False)
        run("systemctl", "--user", "reset-failed", self.name, check=False)
        if self.kwin is not None:
            headless_kwin.stop(self.kwin)
        journal = run("journalctl", "--user", "--no-pager", "-o", "short-precise", "--since",
                      f"@{self.began - 1:.0f}", "-u", self.name, check=False).stdout
        out = getattr(self, "out", self.temp)
        (out / "journal.txt").write_text(journal)
        (out / "report.json").write_text(json.dumps(self.report, indent=2))
        if self.options.keep:
            print(f"kept {self.temp}", file=sys.stderr)
        else:
            shutil.rmtree(self.temp, ignore_errors=True)
        return False

    def record(self, key, entry):
        """Append `entry` to the report list `key` and print it."""
        self.report.setdefault(key, []).append(entry)
        print(json.dumps(entry), flush=True)

    def start(self, properties=ONE_SHOT):
        """Start the unit: `<launcher> serve` with `properties` and the fixed contract."""
        run(*systemd_run_args(self.name, self.launcher, self.environment, properties))

    def show(self, *keys):
        text = run("systemctl", "--user", "show", self.name, "-p", ",".join(keys)).stdout
        return dict(line.split("=", 1) for line in text.splitlines() if "=" in line)

    def own(self, pid):
        """`pid`, checked to live in this unit's cgroup: only its own processes get signals."""
        cgroup = Path(f"/proc/{pid}/cgroup").read_text()
        require(f"/{self.name}/" in cgroup, f"pid {pid} is not in {self.name}: {cgroup!r}")
        return pid

    def cli(self, *args):
        return run(self.engine, "manager", *args, "--state-dir", self.state, check=False,
                   env=self.client_env)

    def status(self):
        result = self.cli("status")
        return json.loads(result.stdout) if result.returncode == 0 else None

    def change(self, change):
        """Ask for `change` once the manager has seen its monitors."""
        wait(lambda: knows(self.status(), change), 30, "the monitors of the change")
        config = self.temp / "change.json"
        config.write_text(json.dumps(change))
        result = self.cli("change", "--config", config)
        require(result.returncode == 0, f"change failed: {result.stderr.strip()}")
