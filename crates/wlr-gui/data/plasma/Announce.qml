// Tells the running Wallarium that this wallpaper type came to a desktop or
// left it. Plasma itself signals only a change made in its settings, not one
// made by a script such as plasma-apply-wallpaperimage.
// A file of its own: Plasma before 6.2 has no such module, and there the type
// still has to load.
import QtQuick
import org.kde.plasma.workspace.dbus as DBus

QtObject {
    function announce() {
        DBus.SessionBus.asyncCall({
            service: "io.github.wallarium.Desktop",
            path: "/io/github/wallarium/KWinDesktop",
            iface: "io.github.wallarium.KWinDesktop1",
            member: "TypeChanged",
            signature: "",
            arguments: [],
        });
    }

    Component.onCompleted: announce()
    Component.onDestruction: announce()
}
