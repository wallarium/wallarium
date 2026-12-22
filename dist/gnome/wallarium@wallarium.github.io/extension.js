// The part of Wallarium that runs inside GNOME Shell. Mutter lets no client
// place a window below all others and shows no other program which windows
// cover the desktop, so this extension does exactly these two things, on
// request over the D-Bus session bus:
//
//   Claim(output)   the caller is about to open the wallpaper window of the
//                   output; windows of the caller's process with that tag
//                   become desktop windows while the caller stays on the bus;
//   WatchLayout()   the caller gets a snapshot of outputs and windows (no
//                   titles, no application names) after every change, until
//                   it leaves the bus.
//
// It draws nothing, starts nothing and overrides nothing of the Shell.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

import {LayoutFeed} from './layoutFeed.js';
import {addClaim, claimants, dropClaims, WallpaperWindows} from './wallpaperWindows.js';

const BUS_NAME = 'io.github.wallarium.GnomeShell';
const OBJECT_PATH = '/io/github/wallarium/GnomeShell';
const INTERFACE = 'io.github.wallarium.GnomeShell1';
const INTERFACE_XML = `
<node>
  <interface name="${INTERFACE}">
    <method name="Claim"><arg type="s" direction="in" name="output"/></method>
    <method name="WatchLayout"/>
  </interface>
</node>`;

// Callers on the bus and what they asked for.
class Callers {
    constructor(onGone) {
        this._onGone = onGone;
        this._watches = new Map();
    }

    // Calls onGone(sender) once the sender leaves the bus.
    watch(sender) {
        if (this._watches.has(sender))
            return;
        this._watches.set(sender, Gio.bus_watch_name_on_connection(
            Gio.DBus.session, sender, Gio.BusNameWatcherFlags.NONE, null, () => {
                this._unwatch(sender);
                this._onGone(sender);
            }));
    }

    _unwatch(sender) {
        Gio.bus_unwatch_name(this._watches.get(sender));
        this._watches.delete(sender);
    }

    destroy() {
        for (const sender of [...this._watches.keys()])
            this._unwatch(sender);
    }
}

export default class WallariumExtension extends Extension {
    enable() {
        this._windows = new WallpaperWindows();
        this._feed = new LayoutFeed();
        this._callers = new Callers(sender => {
            dropClaims(sender);
            this._feed.remove(sender);
        });
        for (const sender of claimants())
            this._callers.watch(sender);
        this._object = Gio.DBusExportedObject.wrapJSObject(INTERFACE_XML, this);
        this._object.export(Gio.DBus.session, OBJECT_PATH);
        // Last: whoever sees the name can call the object.
        this._name = Gio.bus_own_name_on_connection(
            Gio.DBus.session, BUS_NAME, Gio.BusNameOwnerFlags.NONE, null, null);
    }

    // The extension also runs on the lock screen ("unlock-dialog"): switched
    // off there, it would close the wallpaper on every lock, and Wallarium
    // would have to start it again on every unlock.
    disable() {
        Gio.bus_unown_name(this._name);
        this._name = 0;
        this._object.unexport();
        this._object = null;
        this._callers.destroy();
        this._callers = null;
        this._feed.destroy();
        this._feed = null;
        this._windows.destroy();
        this._windows = null;
    }

    ClaimAsync([output], invocation) {
        const sender = invocation.get_sender();
        // The bus daemon knows the process behind the caller; a process id in
        // the call itself would prove nothing.
        Gio.DBus.session.call(
            'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
            'GetConnectionUnixProcessID', new GLib.Variant('(s)', [sender]),
            new GLib.VariantType('(u)'), Gio.DBusCallFlags.NONE, -1, null,
            (connection, result) => {
                let pid;
                try {
                    [pid] = connection.call_finish(result).deepUnpack();
                } catch (error) {
                    invocation.return_dbus_error(`${INTERFACE}.Error.UnknownCaller`, error.message);
                    return;
                }
                // Switched off for good meanwhile: nobody would hold the window at the bottom.
                if (!this._callers) {
                    invocation.return_dbus_error(`${INTERFACE}.Error.Disabled`, 'the extension is switched off');
                    return;
                }
                addClaim(sender, pid, output);
                this._callers.watch(sender);
                invocation.return_value(null);
            });
    }

    WatchLayoutAsync(_parameters, invocation) {
        const sender = invocation.get_sender();
        this._callers.watch(sender);
        invocation.return_value(null);
        this._feed.add(sender);
    }
}
