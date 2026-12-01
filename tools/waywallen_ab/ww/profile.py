"""Create a disposable Waywallen 0.6.1 profile and populate its Workshop catalog."""

from contextlib import closing
from pathlib import Path
import shutil
import sqlite3
import time


PLUGIN = "org.waywallen.open-wallpaper-engine"
PLUGIN_SOURCE = Path.home() / ".local/share/waywallen/plugins" / PLUGIN
WORKSHOP = Path("steamapps/workshop/content/431960")
ASSETS = Path("steamapps/common/wallpaper_engine/assets")
INTEL_ICD = Path("/usr/share/vulkan/icd.d/intel_icd.json")


class Profile:
    def __init__(self, root, wayland):
        self.env = {}
        for key, name in (
            ("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "runtime"),
        ):
            path = root / name
            path.mkdir(mode=0o700, parents=True)
            self.env[key] = str(path)
        self.env.update(WAYLAND_DISPLAY=str(wayland), XDG_SESSION_TYPE="wayland",
                        WAYLAND_DEBUG="client")
        config_dir = root / "config/waywallen"
        config_dir.mkdir()
        self.config = config_dir / "config.toml"
        self.db = root / "data/waywallen/waywallen-v2.db"
        self.library = root / "steam-library"
        self.items = {}
        self.configure()
        shutil.copytree(PLUGIN_SOURCE, root / "data/waywallen/plugins" / PLUGIN)

    def environment(self, base):
        env = {**base, **self.env}
        for key in ("NIRI_SOCKET", "SWAYSOCK", "DISPLAY", "WAYLAND_SOCKET", "DBUS_STARTER_ADDRESS",
                    "DBUS_STARTER_BUS_TYPE"):
            env.pop(key, None)
        if INTEL_ICD.is_file():
            env.setdefault("VK_DRIVER_FILES", str(INTEL_ICD))
        return env

    def stage(self, projects, assets):
        content = self.library / WORKSHOP
        content.mkdir(parents=True)
        for project in projects:
            # list_dirs() ignores directory symlinks. Copy projects to keep the
            # complete package under the library and leave the original intact.
            shutil.copytree(project, content / project.name, symlinks=True)
        asset_link = self.library / ASSETS
        asset_link.parent.mkdir(parents=True)
        asset_link.symlink_to(assets, target_is_directory=True)

    def configure(self, item_id=None, kind=None, audio=False):
        last = f'last_wallpaper = "{item_id}"\n' if item_id is not None else ""
        enabled = "true" if audio else "false"
        volume = 30 if audio else 0
        config = f"""[global]
{last}queue_mode = "sequential"
rotation_secs = 0
mute_when_other_audio = false
audio_capture_enabled = false
manual_muted = false
plugin_update_notifications = false
duplicate_renderers_for_same_wallpaper = false
autostart_enabled = false

[global.renderer]
enable_audio = {enabled}
volume = {volume}

[global.layout]
fillmode = "preserve_aspect_crop"
align = "center"
rotation = "normal"

[global.pause_effect]
kind = "none"

[global.transition]
kind = "none"
duration_ms = 500
angle = 0
"""
        for plugin in ("waywallen-image", "waywallen-video", "waywallen-gltf",
                       "wescene-renderer", "weweb-renderer"):
            video = plugin == "waywallen-video"
            config += f"""
[plugin.{plugin}]
render_node = ""
resolution = "-2"
custom_extent = "1080"
fps = "{60 if kind == "video" and video else 30}"
enable_audio = "{enabled if video else 'false'}"
volume = "{100 if audio and video else 0}"
"""
            if video:
                config += 'loop_file = "inf"\nhwdec = "auto"\n'
            if plugin == "wescene-renderer":
                config += 'msaa = "1"\nhwdec = "auto"\n'
            if plugin == "weweb-renderer":
                config += 'remote_debugging_port = "0"\nshared_texture_enabled = "true"\n'
        # Each run falls back to the global item on every display. Replacing
        # the whole file also discards per-display prefs saved by the last run.
        self.config.write_text(config, encoding="utf-8")

    def query(self, sql):
        if not self.db.is_file():
            return []
        with closing(sqlite3.connect(self.db.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as db:
            try:
                return db.execute(sql).fetchall()
            except sqlite3.OperationalError as error:
                if "no such table" not in str(error) and "locked" not in str(error):
                    raise
                return []

    def wait_for_plugin(self, alive):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            alive()
            candidates = self.query("SELECT id FROM source_plugin WHERE name = 'wallpaper_engine'")
            if candidates:
                return candidates[0][0]
            time.sleep(.2)
        raise RuntimeError("Waywallen did not register the wallpaper_engine source plugin")

    def register_library(self, plugin_id):
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("PRAGMA foreign_keys = ON")
            db.execute("INSERT INTO library(plugin_id,path,name) VALUES (?,?,?)",
                       (plugin_id, str(self.library), "Night A/B"))

    def scan(self, expected, alive):
        deadline = time.monotonic() + 60
        errors = {}
        while time.monotonic() < deadline:
            alive()
            rows = self.query(
                "SELECT item.id, lower(item.type), item.external_id, item.path FROM item "
                "JOIN source_plugin AS p ON p.id = item.plugin_id "
                "JOIN library AS l ON l.id = item.library_id WHERE p.name = 'wallpaper_engine'"
            )
            errors.clear()
            for ident, kind in expected.items():
                prefix = WORKSHOP / ident
                found = [(item, path) for item, item_kind, external_id, path in rows
                         if external_id == ident and item_kind == kind
                         and Path(path).is_relative_to(prefix)]
                if len(found) == 1:
                    self.items[ident] = found[0]
                else:
                    self.items.pop(ident, None)
                    errors[ident] = (f"Waywallen: expected one {kind} item with external_id={ident}, "
                                     f"found {len(found)} in the isolated catalog")
            if not errors:
                break
            time.sleep(.25)
        return errors


def command(binary, preparation=False):
    # systemd-run is invoked on the host user bus. Only the daemon (and its
    # descendants) gets this new D-Bus session.
    args = ["dbus-run-session", "--", str(binary), "--no-ui", "--no-tray"]
    if preparation:
        return [*args, "--no-display", "--no-restore"]
    return [*args, "--display-backend", "layer-shell"]
