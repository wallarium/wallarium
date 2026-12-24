// The manager's side of every KWin script of wallarium; this text precedes
// the script itself.
//
// Events only: `feed` turns a burst of KWin signals into one delivery, and
// nothing runs while the desktop is idle.
//
// Whether the manager is there is the bus's knowledge, asked with every event:
// its unique name is never given to another connection, so a name nobody has
// means that the manager is gone, and the script unloads itself. Silence means
// nothing: a stopped manager reads its deliveries when it goes on.
"use strict";

const PEER = "__PEER__";
const PLUGIN = "__PLUGIN__";
const COALESCE_MS = 50;
// KWin drops a reply after 25 s (the default of QtDBus) and does not call the
// callback then, nor for an error: past this time a delivery has none coming.
const ANSWER_MS = 30000;

function singleShot(interval, run) {
    const timer = new QTimer();
    timer.singleShot = true;
    timer.interval = interval;
    timer.timeout.connect(run);
    return timer;
}

function unloadWithoutPeer() {
    callDBus("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", PEER, (owned) => {
        if (!owned) {
            callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", PLUGIN);
        }
    });
}

// Returns what to call on every change: it delivers `compose()` to the
// manager. One delivery at a time, and the next one tells what is true when it
// is sent: the bus keeps everything a stopped manager has not read.
function feed(path, face, method, compose) {
    let stale = false;
    const settle = () => {
        answer.stop();
        if (stale) {
            send();
        }
    };
    const answer = singleShot(ANSWER_MS, settle);
    const send = () => {
        unloadWithoutPeer();
        stale = answer.active;
        if (!stale) {
            answer.start();
            callDBus(PEER, path, face, method, compose(), settle);
        }
    };
    const burst = singleShot(COALESCE_MS, send);
    return () => {
        if (!burst.active) {
            burst.start();
        }
    };
}

