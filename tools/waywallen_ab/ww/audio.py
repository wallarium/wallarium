"""Per-run Pulse socket whose server can route to only one null sink."""

from contextlib import ExitStack, contextmanager
import json
import shutil
import subprocess
import time

from measure import stop
from ww.process import CleanupError, defer_interrupts


PIPEWIRE_CONFIG = """
context.properties = {
    core.daemon = true
    core.name = night-audio
    support.dbus = false
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
    { name = libpipewire-module-protocol-pulse }
]
context.objects = [
    { factory = spa-node-factory
      args = { factory.name = support.node.driver node.name = Night-Driver
               node.group = pipewire.dummy node.driver = true priority.driver = 20000 } }
]
pulse.properties = { server.address = [ SOCKET ] }
"""


def silent_environment(base, root):
    alsa = root / "alsa.conf"
    alsa.write_text("pcm.!default { type null }\n", encoding="utf-8")
    pulse = root / "pulse-client.conf"
    pulse.write_text("autospawn = no\n", encoding="utf-8")
    env = dict(base, PULSE_SERVER="unix:/nonexistent", PULSE_CLIENTCONFIG=str(pulse),
               PULSE_RUNTIME_PATH=str(root), ALSA_CONFIG_PATH=str(alsa),
               PIPEWIRE_RUNTIME_DIR=str(root), PIPEWIRE_REMOTE="night-no-host",
               JACK_NO_START_SERVER="1")
    for key in ("PULSE_SINK", "PULSE_SOURCE", "PULSE_COOKIE", "PIPEWIRE_CORE"):
        env.pop(key, None)
    return env


def dependencies():
    if shutil.which("pulseaudio"):
        return ("pactl",)
    return ("pactl", "pipewire", "wireplumber")


class NullAudio:
    def __init__(self, root, name, env, log):
        self.root = root
        self.sink = name
        self.log = log
        self.socket = root / "pulse.sock"
        self.env = dict(env, PULSE_SERVER=f"unix:{self.socket}", PULSE_SINK=name)
        self.server_env = dict(self.env, HOME=str(root), XDG_RUNTIME_DIR=str(root),
                               XDG_CONFIG_HOME=str(root), XDG_CACHE_HOME=str(root),
                               XDG_DATA_HOME=str(root), XDG_STATE_HOME=str(root),
                               PIPEWIRE_REMOTE="night-audio", PIPEWIRE_CORE="night-audio",
                               LC_ALL="C")
        for key in ("PIPEWIRE_CONFIG_DIR", "PIPEWIRE_CONFIG_PREFIX", "PIPEWIRE_CONFIG_NAME",
                    "WIREPLUMBER_CONFIG_DIR", "WIREPLUMBER_CONFIG_NAME", "DBUS_SESSION_BUS_ADDRESS"):
            self.server_env.pop(key, None)

    def pactl(self, *args):
        return subprocess.check_output(["pactl", *args], env=self.server_env, text=True, timeout=4,
                                       stderr=subprocess.PIPE).strip()

    def start(self, stack, argv):
        with self.log.open("ab") as log, defer_interrupts():
            process = subprocess.Popen(argv, env=self.server_env, stdin=subprocess.DEVNULL,
                                       stdout=log, stderr=log)
            stack.callback(stop, process)
        return process

    def ready(self, process):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if process.poll() is not None:
                break
            if self.socket.is_socket():
                try:
                    self.pactl("info")
                    return
                except subprocess.CalledProcessError:
                    pass
            time.sleep(.15)
        raise RuntimeError(f"isolated Pulse server did not start; see {self.log}")

    def module(self, stack, *args):
        with defer_interrupts():
            number = self.pactl("load-module", *args)
            if not number.isdecimal():
                raise RuntimeError(f"invalid Pulse module number: {number}")
            stack.callback(self.pactl, "unload-module", number)

    def sink_index(self, wait=False):
        deadline = time.monotonic() + 5
        while True:
            sinks = json.loads(self.pactl("-f", "json", "list", "sinks"))
            if len(sinks) == 1 and sinks[0]["name"] == self.sink:
                return sinks[0]["index"]
            if sinks or not wait or time.monotonic() >= deadline:
                raise RuntimeError("the isolated Pulse server must expose exactly the run's null sink")
            time.sleep(.1)

    @contextmanager
    def running(self):
        stack = ExitStack()
        try:
            if shutil.which("pulseaudio"):
                ctl = self.root / "control.sock"
                server = self.start(stack, ["pulseaudio", "-n", "--daemonize=no", "--exit-idle-time=-1",
                                            "-L", f"module-native-protocol-unix socket={ctl} auth-anonymous=1"])
                self.socket = ctl
                self.server_env["PULSE_SERVER"] = f"unix:{ctl}"
                self.ready(server)
                self.module(stack, "module-native-protocol-unix",
                            f"socket={self.root / 'pulse.sock'}", "auth-anonymous=1")
            else:
                # PipeWire has no loadable module-native-protocol-unix. Its
                # private Pulse protocol module binds the sole playback socket.
                config = self.root / "night-audio.conf"
                address = json.dumps(f"unix:{self.socket}")
                config.write_text(PIPEWIRE_CONFIG.replace("SOCKET", address), encoding="utf-8")
                server = self.start(stack, ["pipewire", "-c", str(config)])
                self.ready(server)
                self.start(stack, ["wireplumber", "--profile=policy"])
            self.module(stack, "module-null-sink", f"sink_name={self.sink}")
            self.sink_index(wait=True)
            self.verify()
            yield self
        finally:
            with defer_interrupts():
                try:
                    stack.close()
                except (OSError, subprocess.SubprocessError) as error:
                    raise CleanupError(f"isolated audio cleanup: {error}") from error

    def verify(self):
        sink = self.sink_index()
        streams = json.loads(self.pactl("-f", "json", "list", "sink-inputs"))
        pids = []
        for stream in streams:
            pid = stream["properties"].get("application.process.id")
            if str(stream["sink"]) != str(sink):
                raise RuntimeError(f"Pulse sink-input from PID {pid} is outside {self.sink}")
            pids.append(pid)
        return pids
