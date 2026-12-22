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

    onDesktopViewChanged: {
        if (desktopView) {
            desktopView.color = "transparent";
        }
    }
    // The colour DesktopView starts with.
    Component.onDestruction: {
        if (desktopView) {
            desktopView.color = "black";
        }
    }
}
