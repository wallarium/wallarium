// Snapshots of outputs and windows for Wallarium, in the format of its KWin
// script. This only reads and decides nothing: Wallarium itself judges which
// output is covered. Titles and application names are left out.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const OBJECT_PATH = '/io/github/wallarium/GnomeLayout';
const INTERFACE = 'io.github.wallarium.GnomeLayout1';
const COALESCE_MS = 50;
const ANSWER_TIMEOUT_MS = 10000;

const KINDS = new Map([
    [Meta.WindowType.NORMAL, 'normal'],
    [Meta.WindowType.DESKTOP, 'desktop'],
    [Meta.WindowType.DOCK, 'dock'],
    [Meta.WindowType.DIALOG, 'dialog'],
    [Meta.WindowType.MODAL_DIALOG, 'dialog'],
    [Meta.WindowType.UTILITY, 'utility'],
]);

function connectors() {
    const names = new Map(); // monitor index -> connector
    const manager = global.backend.get_monitor_manager();
    for (const monitor of manager.get_monitors()) {
        const connector = monitor.get_connector();
        const index = manager.get_monitor_for_connector(connector);
        if (index >= 0 && !names.has(index))
            names.set(index, connector);
    }
    return names;
}

function describe(window, names) {
    const {x, y, width, height} = window.get_frame_rect();
    const workspace = window.is_on_all_workspaces() ? null : window.get_workspace();
    return {
        x, y, width, height,
        output: names.get(window.get_monitor()) ?? '',
        layer: window.get_layer(),
        kind: KINDS.get(window.get_window_type()) ?? 'other',
        fullscreen: window.is_fullscreen(),
        minimized: window.minimized,
        hidden: !window.showing_on_its_workspace(),
        showDesktop: false,
        desktops: workspace ? [`${workspace.index()}`] : [],
        activities: [],
    };
}

function snapshot() {
    const names = connectors();
    const desktop = `${global.workspace_manager.get_active_workspace_index()}`;
    const outputs = [...names].map(([index, name]) => {
        const {x, y, width, height} = global.display.get_monitor_geometry(index);
        return {name, x, y, width, height, desktop};
    });
    const windows = global.display.list_all_windows()
        .map(window => describe(window, names));
    return JSON.stringify({version: 1, activity: '', outputs, windows});
}

export class LayoutFeed {
    constructor() {
        this._watchers = new Map(); // bus name -> {sending, stale}
        this._timer = 0;
        this._cancellable = null;
    }

    add(sender) {
        if (this._watchers.size === 0)
            this._start();
        this._watchers.set(sender, {sending: false, stale: false});
        this._schedule();
    }

    remove(sender) {
        if (this._watchers.delete(sender) && this._watchers.size === 0)
            this._stop();
    }

    // Nothing is watched while nobody asks.
    _start() {
        this._cancellable = new Gio.Cancellable();
        const changed = () => this._schedule();
        global.display.connectObject(
            'window-created', (_display, window) => {
                this._watch(window);
                changed();
            },
            'showing-desktop-changed', changed,
            'grab-op-end', changed,
            this);
        global.workspace_manager.connectObject('active-workspace-changed', changed, this);
        Main.layoutManager.connectObject('monitors-changed', changed, this);
        for (const window of global.display.list_all_windows())
            this._watch(window);
    }

    _stop() {
        this._cancellable.cancel();
        this._cancellable = null;
        if (this._timer)
            GLib.source_remove(this._timer);
        this._timer = 0;
        global.display.disconnectObject(this);
        global.workspace_manager.disconnectObject(this);
        Main.layoutManager.disconnectObject(this);
        for (const window of global.display.list_all_windows())
            window.disconnectObject(this);
    }

    _watch(window) {
        const changed = () => this._schedule();
        // An interactive move or resize counts once, when it ends.
        const moved = () => {
            if (!global.display.is_grabbed())
                this._schedule();
        };
        window.connectObject(
            'position-changed', moved,
            'size-changed', moved,
            'workspace-changed', changed,
            'notify::fullscreen', changed,
            'notify::minimized', changed,
            'notify::window-type', changed,
            'unmanaged', () => {
                window.disconnectObject(this);
                this._schedule();
            }, this);
    }

    _schedule() {
        if (this._timer || this._watchers.size === 0)
            return;
        this._timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, COALESCE_MS, () => {
            this._timer = 0;
            const text = snapshot();
            for (const [sender, watcher] of this._watchers)
                this._send(sender, watcher, text);
            return GLib.SOURCE_REMOVE;
        });
    }

    // One snapshot at a time: the next one waits for the answer.
    _send(sender, watcher, text) {
        if (watcher.sending) {
            watcher.stale = true;
            return;
        }
        watcher.sending = true;
        watcher.stale = false;
        Gio.DBus.session.call(
            sender, OBJECT_PATH, INTERFACE, 'Snapshot', new GLib.Variant('(s)', [text]),
            null, Gio.DBusCallFlags.NO_AUTO_START, ANSWER_TIMEOUT_MS, this._cancellable,
            (connection, result) => {
                watcher.sending = false;
                try {
                    connection.call_finish(result);
                } catch (error) {
                    // No answer in time: Wallarium is slow or stopped and may
                    // hold an old picture, so it gets a fresh one until it
                    // answers. One that left the bus is removed by its watch.
                    watcher.stale ||= error.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.TIMED_OUT) ||
                        error.matches?.(Gio.DBusError, Gio.DBusError.NO_REPLY);
                }
                if (watcher.stale && this._watchers.get(sender) === watcher)
                    this._schedule();
            });
    }

    destroy() {
        if (this._watchers.size > 0)
            this._stop();
        this._watchers.clear();
    }
}
