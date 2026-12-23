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

    // Qt tells the compositor once, when it creates a surface, that an opaque
    // window hides what is below, and never takes it back
    // (`QWaylandWindow::setOpaqueArea`). A window already on screen is
    // therefore shown anew, as DesktopView does to change its screen.
    //
    // The colour is never given back. One view serves the desktops of all
    // activities, so an item on its way out may belong to another one than
    // the desktop shown now. Under any other type it makes no difference: with
    // nothing below, what that type leaves unpainted is black either way.
    onDesktopViewChanged: {
        const view = desktopView;
        if (!view) {
            return;
        }
        if (view.color.a !== 0) {
            view.color = "transparent";
            if (view.visible) {
                view.close();
                view.visible = true;
            }
        }
        answer();
    }

    // Wallarium's settings switch desktops to this type and have to know that
    // it really came: Plasma takes the name of a type it cannot load, too.
    function answer() {
        if (configuration.Attempt && configuration.Shown !== configuration.Attempt) {
            configuration.Shown = configuration.Attempt;
            configuration.writeConfig();
        }
    }

    Loader {
        source: "Announce.qml"
    }
}
