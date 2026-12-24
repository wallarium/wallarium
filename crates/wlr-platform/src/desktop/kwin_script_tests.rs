//! What the scripts do inside KWin while the manager answers, is stopped or
//! is gone: their whole text runs in QuickJS on the KWin of
//! `fixtures/kwin/host.js`.
use rquickjs::{CatchResultExt, Context, FromJs, Runtime};

use super::super::{kwin, plasma};
use super::text;

/// A loaded script that has delivered its first report, with the activity
/// `first`.
struct Script {
    name: &'static str,
    context: Context,
}

impl Script {
    /// Every script this engine loads into KWin.
    fn all() -> [Self; 2] {
        [
            ("layout", kwin::SCRIPT.to_owned()),
            ("desktop", plasma::script(None)),
        ]
        .map(|(name, part)| {
            let context = Context::full(&Runtime::new().unwrap()).unwrap();
            let script = Self { name, context };
            script.run::<()>(include_str!("fixtures/kwin/host.js"));
            script.run::<()>("workspace.currentActivity = 'first'");
            script.run::<()>(&text(&part, ":1.42", "plugin"));
            script.run::<()>("advance(1000)");
            assert_eq!(script.read(), ["first"], "{name}");
            script
        })
    }

    fn run<T: for<'js> FromJs<'js>>(&self, code: &str) -> T {
        self.context.with(|ctx| {
            let mut options = rquickjs::context::EvalOptions::default();
            options.strict = false;
            ctx.eval_with_options(format!("{code}\n"), options)
                .catch(&ctx)
                .unwrap_or_else(|error| panic!("{}: {error}", self.name))
        })
    }

    /// The activities the manager was told, in order.
    fn read(&self) -> Vec<String> {
        self.run("host.read")
    }

    fn loaded(&self) -> bool {
        self.run("host.loaded")
    }
}

#[test]
fn kwin_scripts_deliver_a_burst_once_and_then_every_change() {
    for script in Script::all() {
        script.run::<()>("host.change('a'); advance(10); host.change('b'); advance(1000)");
        script.run::<()>("host.change('c'); advance(1000)");
        assert_eq!(script.read(), ["first", "b", "c"], "{}", script.name);
        assert!(script.run::<bool>("pending.length === 0"), "idle");
    }
}

#[test]
fn kwin_scripts_outlive_a_stopped_manager_and_tell_it_the_last_state() {
    // Below and above the time after which KWin drops a reply.
    for stopped in [14, 26, 29, 600] {
        for script in Script::all() {
            let case = format!("{}, {stopped} s", script.name);
            script.run::<()>("host.manager = 'stopped'");
            script.run::<()>(&format!(
                "for (let i = 0; i < {stopped} * 10; i++) {{ host.change(`${{i}}`); advance(100); }}"
            ));
            script.run::<()>("host.change('last'); advance(100)");
            assert!(script.loaded(), "{case}");
            // The bus keeps what is not read: it must not grow with the changes.
            let waiting: usize = script.run("host.waiting.length");
            assert!(waiting <= 1 + stopped / 30, "{case}: {waiting} waiting");
            script.run::<()>("host.resume(); advance(5000)");
            assert_eq!(script.read().last().unwrap(), "last", "{case}");
            // And it goes on as before.
            script.run::<()>("host.change('next'); advance(1000)");
            assert_eq!(script.read().last().unwrap(), "next", "{case}");
        }
    }
}

#[test]
fn kwin_scripts_deliver_the_next_change_after_an_error() {
    for script in Script::all() {
        script.run::<()>("host.manager = 'refuses'; host.change('lost'); advance(1000)");
        script.run::<()>("host.manager = 'answers'; host.change('next'); advance(28000)");
        // KWin does not tell the script about the error: it still waits.
        assert_eq!(script.read(), ["first"], "{}", script.name);
        script.run::<()>("advance(2000)");
        assert_eq!(script.read(), ["first", "next"], "{}", script.name);
        assert!(script.loaded(), "{}", script.name);
        script.run::<()>("host.change('after'); advance(1000)");
        assert_eq!(script.read(), ["first", "next", "after"], "{}", script.name);
    }
}

#[test]
fn kwin_scripts_unload_with_the_first_change_after_the_manager_is_gone() {
    for script in Script::all() {
        script.run::<()>("host.manager = 'gone'; advance(60000)");
        assert!(script.loaded(), "{}: nothing runs while idle", script.name);
        script.run::<()>("host.change('a'); advance(100)");
        assert!(!script.loaded(), "{}", script.name);
    }
    // Killed while it was stopped, with a delivery on its way.
    for script in Script::all() {
        script.run::<()>("host.manager = 'stopped'; host.change('a'); advance(1000)");
        script.run::<()>("host.manager = 'gone'; host.change('b'); advance(100)");
        assert!(!script.loaded(), "{}", script.name);
    }
}
