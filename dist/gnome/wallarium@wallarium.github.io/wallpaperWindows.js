// Wallpaper windows of Wallarium: which windows they are, where they stand
// and that they stay at the very bottom.
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

// A wallpaper window is tagged with this and the connector of its output.
const TAG_PREFIX = 'wallarium:';

// Whether the wallpapers `own` (oldest first) are the lowest windows of `stack`
// (bottom to top), in this order. A replacement wallpaper stands above the one
// it replaces, or it would never be shown; other desktop windows are icons and
// stand above both.
function isAtBottom(stack, own) {
    return own.every((window, index) => stack[index] === window);
}

export class WallpaperWindows {
    constructor() {
        this._claims = []; // {sender, pid, tag}
        this._windows = new Map(); // MetaWindow -> connector, oldest first
        this._settling = 0;

        global.display.connectObject(
            'window-created', (_display, window) => this._watch(window),
            'restacked', () => this._settle(),
            this);
        Main.layoutManager.connectObject(
            'monitors-changed', () => {
                for (const window of this._windows.keys())
                    this._place(window);
            }, this);
    }

    claim(sender, pid, output) {
        this._claims.push({sender, pid, tag: `${TAG_PREFIX}${output}`});
    }

    release(sender) {
        this._claims = this._claims.filter(claim => claim.sender !== sender);
    }

    // The tag arrives right after the window is created and before its first
    // frame, so an accepted window is never shown as an ordinary one.
    _watch(window) {
        if (this._adopt(window))
            return;
        window.connectObject(
            'notify::tag', () => {
                if (this._adopt(window))
                    window.disconnectObject(this._windows);
            },
            'unmanaged', () => window.disconnectObject(this._windows),
            this._windows);
    }

    _adopt(window) {
        const tag = window.get_tag();
        if (!tag?.startsWith(TAG_PREFIX))
            return false;
        const pid = window.get_pid();
        if (!this._claims.some(claim => claim.pid === pid && claim.tag === tag))
            return false;
        this._windows.set(window, tag.slice(TAG_PREFIX.length));
        window.connectObject(
            'position-changed', () => this._place(window),
            'unmanaged', () => {
                window.disconnectObject(this);
                this._windows.delete(window);
            }, this);
        window.set_type(Meta.WindowType.DESKTOP);
        window.hide_from_window_list();
        window.stick();
        this._place(window);
        this._settle();
        return true;
    }

    // Covers the output. An output that is gone has no place: its wallpaper is
    // about to be closed by Wallarium.
    _place(window) {
        const index = global.backend.get_monitor_manager()
            .get_monitor_for_connector(this._windows.get(window));
        if (index < 0)
            return;
        const area = global.display.get_monitor_geometry(index);
        if (!window.get_frame_rect().equal(area))
            window.move_resize_frame(false, area.x, area.y, area.width, area.height);
    }

    // Restores the order once before the next frame. Desktop icons lower their
    // own window from time to time, which puts it below the wallpaper.
    _settle() {
        if (this._settling || this._windows.size === 0)
            return;
        this._settling = global.compositor.get_laters().add(Meta.LaterType.BEFORE_REDRAW, () => {
            this._settling = 0;
            // A wallpaper without a frame yet is not in the desktop layer; the
            // stack changes again when it is shown.
            const own = [...this._windows.keys()]
                .filter(window => window.get_layer() === Meta.StackLayer.DESKTOP);
            // Not global.get_window_actors(): the Desktop Icons extension
            // removes its windows from that list.
            const stack = global.display.sort_windows_by_stacking(
                global.display.list_all_windows());
            if (!isAtBottom(stack, own)) {
                for (const window of own.reverse())
                    window.lower();
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    destroy() {
        if (this._settling)
            global.compositor.get_laters().remove(this._settling);
        this._settling = 0;
        global.display.disconnectObject(this);
        Main.layoutManager.disconnectObject(this);
        for (const window of global.display.list_all_windows())
            window.disconnectObject(this._windows);
        // Without this extension they would be ordinary windows over the whole
        // screen: ask Wallarium to close them.
        for (const window of this._windows.keys()) {
            window.disconnectObject(this);
            window.delete(global.display.get_current_time_roundtrip());
        }
        this._windows.clear();
        this._claims = [];
    }
}
