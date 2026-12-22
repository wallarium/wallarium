// The Wallarium wallpaper type of KDE Plasma. It paints nothing: the desktop
// window becomes transparent, and the wallpaper that Wallarium plays in its
// own surface shows through, under the icons and widgets.
import QtQuick
import org.kde.plasma.plasmoid

WallpaperItem {
    id: root

    // Plasma's desktop view; the lock screen loads wallpaper types too and
    // keeps its opaque window.
    readonly property var desktopView: {
        const view = root.Window.window;
        return view && "screenToFollow" in view ? view : null;
    }

    // The colour is never given back. One view serves the desktops of all
    // activities, so an item on its way out may belong to another one than
    // the desktop shown now. Under any other type it makes no difference: with
    // nothing below, what that type leaves unpainted is black either way.
    onDesktopViewChanged: {
        if (desktopView) {
            desktopView.color = "transparent";
        }
    }

    Loader {
        source: "Announce.qml"
    }
}
