// The manager's side of every KWin script of wallarium; this text precedes
// the script itself.
//
// Events only: `coalesced` turns a burst of KWin signals into one send, and
// nothing runs while the desktop is idle.
//
// The manager answers every delivery. When an answer does not come, the
// manager is gone (crashed, killed), and the script unloads itself so that a
// stale copy does not keep calling a name nobody owns.
"use strict";

const PEER = "__PEER__";
const PLUGIN = "__PLUGIN__";
const COALESCE_MS = 50;
const ACK_TIMEOUT_MS = 10000;

const ack = new QTimer();
ack.singleShot = true;
ack.interval = ACK_TIMEOUT_MS;
ack.timeout.connect(() => {
    callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", PLUGIN);
});

function deliver(path, face, method, text) {
    callDBus(PEER, path, face, method, text, () => ack.stop());
    if (!ack.active) {
        ack.start();
    }
}

function coalesced(send) {
    const timer = new QTimer();
    timer.singleShot = true;
    timer.interval = COALESCE_MS;
    timer.timeout.connect(send);
    return () => {
        if (!timer.active) {
            timer.start();
        }
    };
}

