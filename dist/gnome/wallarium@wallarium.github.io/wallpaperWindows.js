// Wallpaper windows of Wallarium: which windows they are, where they stand
// and that they stay at the very bottom.
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

// A wallpaper window is tagged with this and the connector of its output.
const TAG_PREFIX = 'wallarium:';

// Who may show a wallpaper: {sender, pid, tag}. GNOME Shell switches an
// extension off and on again whenever one enabled before it is switched off.
// The callers do not notice and will not ask again, so this list outlives
// disable(). It is plain data: nothing runs or listens while the extension is
// off, and enable() drops the claims of callers that have left the bus.
let claims = [];

export function addClaim(sender, pid, output) {
    claims.push({sender, pid, tag: `${TAG_PREFIX}${output}`});
}

export function dropClaims(sender) {
    claims = claims.filter(claim => claim.sender !== sender);
}

export function claimants() {
    return new Set(claims.map(claim => claim.sender));
}

// Whether the wallpapers `own` (oldest first) are the lowest windows of `stack`
// (bottom to top), in this order. A replacement wallpaper stands above the one
// it replaces, or it would never be shown; other desktop windows are icons and
// stand above both.
function isAtBottom(stack, own) {
    return own.every((window, index) => stack[index] === window);
}

export class WallpaperWindows {
    constructor() {
        this._windows = new Map(); // MetaWindow -> connector, oldest first
        this._settling = 0;

        global.display.connectObject(
            'window-created', (_display, window) => this._watch(window),
            'restacked', () => this._settle(),
            this);
        Main.layoutManager.connectObject(
            'monitors-changed', () => this._settle(), this);
        // A window may have been created while the extension was off.
        for (const window of global.display.list_all_windows())
            this._watch(window);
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
        if (!claims.some(claim => claim.pid === pid && claim.tag === tag))
            return false;
        this._windows.set(window, tag.slice(TAG_PREFIX.length));
        window.connectObject(
            'position-changed', () => this._settle(),
            'size-changed', () => this._settle(),
            'unmanaged', () => {
                window.disconnectObject(this);
                this._windows.delete(window);
            }, this);
        window.set_type(Meta.WindowType.DESKTOP);
        window.hide_from_window_list();
        window.stick();
        // The size reaches Wallarium before its first frame. The position does
        // not survive until then: a window without a frame has none, and Mutter
        // places it when the frame comes.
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

    // Restores place and order, at most once a frame, before the next one is
    // painted. A window that refuses its size asks for this again only when it
    // changes, so nothing repeats by itself. Desktop icons lower their own
    // window from time to time, which puts it below the wallpaper.
    _settle() {
        if (this._settling || this._windows.size === 0)
            return;
        this._settling = global.compositor.get_laters().add(Meta.LaterType.BEFORE_REDRAW, () => {
            this._settling = 0;
            for (const window of this._windows.keys())
                this._place(window);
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
    }
}
