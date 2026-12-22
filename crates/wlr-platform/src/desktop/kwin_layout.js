// Layout seam of wallarium: a KWin script that the manager loads
// over D-Bus (org.kde.kwin.Scripting.loadScript) and that hands it a snapshot
// of what KWin shows. It only reads: it never changes a window, an output or
// a setting, and it decides nothing; the manager classifies the snapshot.
//
// Events only (`coalesced` in kwin_peer.js, which precedes this text): a
// changed window, desktop, activity or output sends one snapshot. An
// interactive move or resize sends once, when it ends.
const PATH = "/io/github/wallarium/KWinLayout";
const INTERFACE = "io.github.wallarium.KWinLayout1";

// KWin exposes no `hiddenByShowDesktop` property to scripts, only the change
// signal, and it toggles every affected window together
// (Workspace::setShowingDesktop). A window starts not hidden: KWin leaves
// show-desktop mode before it adds a window that would break it. Windows
// are kept by object: the engine gives one QObject one wrapper.
const hiddenByShowDesktop = new Set();

function kind(window) {
    if (window.desktopWindow) {
        return "desktop";
    }
    if (window.dock) {
        return "dock";
    }
    if (window.normalWindow) {
        return "normal";
    }
    if (window.dialog) {
        return "dialog";
    }
    if (window.utility) {
        return "utility";
    }
    return "other";
}

function describe(window) {
    const output = window.output;
    return {
        x: window.x,
        y: window.y,
        width: window.width,
        height: window.height,
        output: output ? output.name : "",
        layer: window.layer,
        kind: kind(window),
        fullscreen: window.fullScreen,
        minimized: window.minimized,
        hidden: window.hidden,
        showDesktop: hiddenByShowDesktop.has(window),
        desktops: Array.from(window.desktops, (desktop) => desktop.id),
        activities: Array.from(window.activities),
    };
}

function snapshot() {
    const outputs = Array.from(workspace.screens, (output) => {
        const geometry = output.geometry;
        const desktop = workspace.currentDesktopForScreen(output);
        return {
            name: output.name,
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            height: geometry.height,
            desktop: desktop ? desktop.id : "",
        };
    });
    const windows = Array.from(workspace.stackingOrder)
        .filter((window) => !window.deleted)
        .map(describe);
    return JSON.stringify({
        version: 1,
        activity: workspace.currentActivity,
        outputs: outputs,
        windows: windows,
    });
}

const schedule = coalesced(() => deliver(PATH, INTERFACE, "Snapshot", snapshot()));

function watch(window) {
    window.frameGeometryChanged.connect(() => {
        if (!window.move && !window.resize) {
            schedule();
        }
    });
    window.interactiveMoveResizeFinished.connect(schedule);
    window.fullScreenChanged.connect(schedule);
    window.minimizedChanged.connect(schedule);
    window.desktopsChanged.connect(schedule);
    window.activitiesChanged.connect(schedule);
    window.outputChanged.connect(schedule);
    window.hiddenChanged.connect(schedule);
    window.hiddenByShowDesktopChanged.connect(() => {
        if (hiddenByShowDesktop.has(window)) {
            hiddenByShowDesktop.delete(window);
        } else {
            hiddenByShowDesktop.add(window);
        }
        schedule();
    });
}

workspace.windowAdded.connect((window) => {
    watch(window);
    schedule();
});
workspace.windowRemoved.connect((window) => {
    hiddenByShowDesktop.delete(window);
    schedule();
});
workspace.currentDesktopChanged.connect(schedule);
workspace.currentActivityChanged.connect(schedule);
workspace.desktopsChanged.connect(schedule);
workspace.screensChanged.connect(schedule);
workspace.virtualScreenGeometryChanged.connect(schedule);

for (const window of Array.from(workspace.stackingOrder)) {
    watch(window);
}
schedule();
