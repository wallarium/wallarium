// A KWin for the scripts of kwin_script_tests.rs: `workspace`, `QTimer` and
// `callDBus` with a clock of its own. Replies come later, never inside the
// call; none comes for an error or 25 s after the call
// (`Script::callDBus` in KWin 6.8.4, the default timeout of QtDBus).
let now = 0;
const pending = [];

function after(interval, run) {
    const entry = { at: now + interval, run };
    pending.push(entry);
    return entry;
}

function advance(interval) {
    const end = now + interval;
    for (;;) {
        const next = pending.reduce((a, b) => (b.at < a.at ? b : a), { at: Infinity });
        if (next.at > end) {
            break;
        }
        pending.splice(pending.indexOf(next), 1);
        now = next.at;
        if (host.loaded) {
            next.run();
        }
    }
    now = end;
}

function signal() {
    const slots = [];
    return { connect: (slot) => slots.push(slot), emit: () => slots.forEach((slot) => slot()) };
}

class QTimer {
    timeout = signal();
    entry = null;
    get active() {
        return pending.includes(this.entry);
    }
    stop() {
        if (this.active) {
            pending.splice(pending.indexOf(this.entry), 1);
        }
    }
    start() {
        this.stop();
        this.entry = after(this.interval, () => this.timeout.emit());
    }
}

const workspace = {
    screens: [],
    stackingOrder: [],
    currentActivity: "",
};
for (const name of ["windowAdded", "windowRemoved", "currentDesktopChanged", "currentActivityChanged",
    "desktopsChanged", "screensChanged", "virtualScreenGeometryChanged"]) {
    workspace[name] = signal();
}

const host = {
    peer: ":1.42",
    plugin: "plugin",
    loaded: true,
    manager: "answers", // or "refuses" (an error for every call), "stopped", "gone"
    waiting: [],
    read: [],
    change(activity) {
        workspace.currentActivity = activity;
        workspace.currentActivityChanged.emit();
    },
    answer() {
        for (const { at, text, reply } of this.waiting.splice(0)) {
            this.read.push(JSON.parse(text).activity);
            if (reply && now < at + 25000) {
                after(0, reply);
            }
        }
    },
    resume() {
        this.manager = "answers";
        this.answer();
    },
};

function callDBus(service, path, face, method, ...rest) {
    const reply = typeof rest[rest.length - 1] === "function" ? rest.pop() : null;
    const [argument] = rest;
    if (service === "org.freedesktop.DBus" && method === "NameHasOwner" && argument === host.peer) {
        const owned = host.manager !== "gone";
        after(0, () => reply(owned));
    } else if (service === "org.kde.KWin" && method === "unloadScript" && argument === host.plugin) {
        host.loaded = false;
    } else if (service === host.peer) {
        if (host.manager === "answers" || host.manager === "stopped") {
            host.waiting.push({ at: now, text: argument, reply });
        }
        if (host.manager === "answers") {
            host.answer();
        }
    } else {
        throw new Error(`unexpected call: ${service} ${method} ${argument}`);
    }
}
