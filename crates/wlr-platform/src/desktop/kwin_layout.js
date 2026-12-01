// Layout seam of wallarium: a KWin script that the manager loads
// over D-Bus (org.kde.kwin.Scripting.loadScript) and that hands it a snapshot
// of what KWin shows. It only reads: it never changes a window, an output or
// a setting, and it decides nothing; the manager classifies the snapshot.
//
// Events only: a changed window, desktop, activity or output starts one
// coalescing timer, and its expiry sends one snapshot. Nothing runs while the
// desktop is idle. An interactive move or resize sends once, when it ends.
//
// The manager answers every snapshot. When an answer does not come, the
// manager is gone (crashed, killed), and the script unloads itself so that a
// stale copy does not keep calling a name nobody owns.
"use strict";

const PEER = "__PEER__";
const PLUGIN = "__PLUGIN__";
const PATH = "/io/github/wallarium/KWinLayout";
const INTERFACE = "io.github.wallarium.KWinLayout1";
const COALESCE_MS = 50;
const ACK_TIMEOUT_MS = 10000;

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

const ack = new QTimer();
ack.singleShot = true;
ack.interval = ACK_TIMEOUT_MS;
ack.timeout.connect(() => {
    callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", PLUGIN);
});

function send() {
    callDBus(PEER, PATH, INTERFACE, "Snapshot", snapshot(), () => ack.stop());
    if (!ack.active) {
        ack.start();
    }
}

const coalesce = new QTimer();
coalesce.singleShot = true;
coalesce.interval = COALESCE_MS;
coalesce.timeout.connect(send);

function schedule() {
    if (!coalesce.active) {
        coalesce.start();
    }
}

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
