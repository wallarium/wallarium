// Desktop seam of wallarium: a KWin script that keeps the wallpaper and
// Plasma's desktop window of every output in the right order and reports it.
//
// Both are layer surfaces of the background layer, and KWin orders them by
// the last raise: a new window comes to the top (`Workspace::addWaylandWindow`),
// and a click on the desktop raises Plasma's window over the wallpaper
// (`Workspace::activateWindow`). The manager names the outputs whose Plasma
// desktop lets the wallpaper through (its wallpaper type is Wallarium's):
// there Plasma's window belongs above, with its icons and widgets; on the
// others it is opaque and belongs below. `null` is "not known yet": then the
// script leaves the order alone, but still renews and reports.
//
// It touches nothing but the order of these windows and its own wallpaper.
const PATH = "/io/github/wallarium/KWinDesktop";
const INTERFACE = "io.github.wallarium.KWinDesktop1";
const TRANSPARENT = "__TRANSPARENT__";

function isWallpaper(window) {
    return window.desktopWindow && window.resourceClass === "wallarium";
}

function isPlasma(window) {
    return window.desktopWindow && window.resourceClass === "plasmashell";
}

// The wallpaper and Plasma's desktop windows of `output` among `windows`.
function desktopOf(output, windows) {
    return Array.from(windows).filter((window) =>
        !window.deleted && window.output === output && (isWallpaper(window) || isPlasma(window)));
}

// The windows that belong on top of `output`, when they are not there.
function misplaced(output) {
    const above = TRANSPARENT.includes(output.name) ? isPlasma : isWallpaper;
    const stack = desktopOf(output, workspace.stackingOrder);
    const lowest = stack.findIndex(above);
    const held = lowest < 0 || stack.slice(lowest).every(above);
    return held ? [] : stack.filter(above);
}

// Raising changes the order, which calls `hold` again: once is enough.
let holding = false;
function hold() {
    if (TRANSPARENT === null || holding) {
        return;
    }
    holding = true;
    for (const output of workspace.screens) {
        misplaced(output).forEach((window) => workspace.raiseWindow(window));
    }
    holding = false;
}

// Overview and the desktop grid draw one desktop window per output, the
// newest one (`DesktopBackgroundItem::updateWindow`). When Plasma's is newer
// (plasmashell started after the wallpaper), they would show icons on black:
// close the wallpaper's surface, and its process creates a new one.
const closed = new Set();
function renew() {
    for (const output of workspace.screens) {
        const created = desktopOf(output, workspace.windowList());
        if (created.length > 0 && isPlasma(created[created.length - 1])) {
            created.filter((window) => isWallpaper(window) && !closed.has(window)).forEach((window) => {
                closed.add(window);
                window.closeWindow();
            });
        }
    }
}

function report() {
    const outputs = Array.from(workspace.screens, (output) => {
        const windows = desktopOf(output, workspace.stackingOrder);
        return {
            name: output.name,
            plasma: windows.some(isPlasma),
            wallpaper: windows.some(isWallpaper),
            held: TRANSPARENT !== null && misplaced(output).length === 0,
        };
    });
    return JSON.stringify({ version: 1, script: PLUGIN, activity: workspace.currentActivity, outputs: outputs });
}

const schedule = coalesced(() => deliver(PATH, INTERFACE, "Desktop", report()));

function watch(window) {
    if (isWallpaper(window) || isPlasma(window)) {
        window.stackingOrderChanged.connect(hold);
        window.outputChanged.connect(schedule);
    }
}

workspace.windowAdded.connect((window) => {
    if (isWallpaper(window) || isPlasma(window)) {
        watch(window);
        hold();
        renew();
        schedule();
    }
});
workspace.windowRemoved.connect((window) => {
    if (isWallpaper(window) || isPlasma(window)) {
        closed.delete(window);
        schedule();
    }
});
workspace.screensChanged.connect(schedule);
workspace.currentActivityChanged.connect(schedule);

for (const window of Array.from(workspace.stackingOrder)) {
    watch(window);
}
hold();
renew();
schedule();
