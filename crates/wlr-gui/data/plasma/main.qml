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

    // The view this item made transparent. An item on its way out has no
    // window any more, so the view is kept to give its colour back.
    property var clearedView: null

    function clear(view) {
        if (clearedView) {
            // The colour DesktopView starts with.
            clearedView.color = "black";
        }
        clearedView = view;
        if (view) {
            view.color = "transparent";
        }
    }

    onDesktopViewChanged: {
        if (desktopView) {
            clear(desktopView);
        }
    }
    Component.onDestruction: clear(null)

    Loader {
        source: "Announce.qml"
    }
}
