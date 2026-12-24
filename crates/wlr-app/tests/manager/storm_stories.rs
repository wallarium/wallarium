//! Stories of a desktop: commands of a person, deaths of processes at any step
//! of a change, monitors and compositors that go and come. A seed tells one,
//! or a test does, and either way it is fixed before it begins and told in
//! words when it goes wrong. What is judged is what the person sees: the
//! picture on each monitor, the status and the answers to commands. Nothing
//! here looks into the manager; what has to is in [`World`].
use super::*;
use std::fmt;
use wlr_control::protocol::{OutputStatus, RejectedCode};

/// A wallpaper a person can choose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wallpaper {
    First,
    Second,
    /// Every process refuses it before its first frame.
    Broken,
    /// No process ever gets it ready.
    Late,
}

/// The process that dies.
#[derive(Clone, Copy, Debug)]
enum Victim {
    /// The one whose picture was on this monitor before the act.
    Shown(&'static str),
    /// The one started last, if the act started any.
    Newest,
}

#[derive(Clone, Copy, Debug)]
enum Death {
    /// SIGKILL: out of memory, a crash.
    Killed,
    /// It exits as if all were well, without a word.
    Quits,
    /// Its channel closes a pass before it is killed.
    HangsUp,
    /// It is killed, and a process it started lives on: until
    /// [`Act::LeftoversEnd`], or until the manager kills the whole scope.
    LeavesOne,
}

/// What happens to the desktop. The words of a story, see its `Display`.
#[derive(Clone, Debug)]
enum Act {
    Choose {
        wallpaper: Wallpaper,
        on: Vec<&'static str>,
        /// A process dies this many passes into the change, and does not
        /// answer a request to leave before that.
        dies: Option<(Victim, Death, usize)>,
    },
    Dies(Victim, Death),
    Stop(Vec<&'static str>),
    Start(Vec<&'static str>),
    Recover(Vec<&'static str>),
    /// What dead processes left behind ends.
    LeftoversEnd,
    Remove(Vec<&'static str>),
    Volume(&'static str, u8),
    Unplug(Vec<&'static str>),
    PlugAll,
    /// The compositor is gone, and every process with it; `silent` ones do
    /// not say why they end.
    DisplayLost {
        silent: bool,
    },
    DisplayBack,
}

/// What follows an act.
#[derive(Clone, Copy, Debug)]
enum Pause {
    Passes(usize),
    /// Until nothing starts any more.
    Rest,
    /// Until every wait inside the manager is over: the pause before a
    /// restart, the time a wallpaper has to get ready.
    Minutes(usize),
}

/// What a Shared process makes of a wallpaper that shows well on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SharedHealth {
    #[default]
    Shows,
    Refuses,
    /// It never gets ready.
    Late,
}

/// Everything that happens in one run, fixed before it begins: neither the
/// manager nor its timing can change it.
#[derive(Clone, Debug)]
struct Story {
    monitors: usize,
    /// Passes before a new process speaks.
    start_up: usize,
    /// Passes between a goodbye and the exit.
    lingers: usize,
    /// A Shared process refuses its wallpaper before it opens a monitor.
    early_refusals: bool,
    shared: SharedHealth,
    acts: Vec<(Act, Pause)>,
}

impl fmt::Display for Story {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let monitors = OUTPUTS[..self.monitors].join(", ");
        writeln!(
            f,
            "monitors {monitors}; a process speaks after {} passes and exits {} passes after its goodbye{}{}",
            self.start_up,
            self.lingers,
            if self.early_refusals {
                "; a shared one refuses before it opens a monitor"
            } else {
                ""
            },
            match self.shared {
                SharedHealth::Shows => "",
                SharedHealth::Refuses => "; a shared one refuses every wallpaper",
                SharedHealth::Late => "; a shared one never gets ready",
            }
        )?;
        for (index, (act, pause)) in self.acts.iter().enumerate() {
            write!(f, "  {}. {act}", index + 1)?;
            match pause {
                Pause::Passes(passes) => writeln!(f, "; {passes} passes")?,
                Pause::Rest => writeln!(f, "; all comes to rest")?,
                Pause::Minutes(minutes) => writeln!(f, "; {minutes} minutes")?,
            }
        }
        Ok(())
    }
}

impl fmt::Display for Act {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Choose {
                wallpaper,
                on,
                dies,
            } => {
                let wallpaper = match wallpaper {
                    Wallpaper::First => "the first wallpaper",
                    Wallpaper::Second => "the second wallpaper",
                    Wallpaper::Broken => "a broken wallpaper",
                    Wallpaper::Late => "a wallpaper that never gets ready",
                };
                write!(f, "choose {wallpaper} on {}", on.join(", "))?;
                if let Some((victim, death, after)) = dies {
                    write!(f, "; {after} passes later {victim} {death}")?;
                }
                Ok(())
            }
            Self::Dies(victim, death) => write!(f, "{victim} {death}"),
            Self::Stop(on) => write!(f, "stop {}", on.join(", ")),
            Self::Start(on) => write!(f, "start {}", on.join(", ")),
            Self::Recover(on) => write!(f, "recover {}", on.join(", ")),
            Self::LeftoversEnd => f.write_str("what dead processes left behind ends"),
            Self::Remove(on) => write!(f, "remove the wallpaper of {}", on.join(", ")),
            Self::Volume(on, volume) => write!(f, "volume {volume} for the wallpaper of {on}"),
            Self::Unplug(on) => write!(f, "unplug {}", on.join(", ")),
            Self::PlugAll => f.write_str("plug every monitor in"),
            Self::DisplayLost { silent: true } => {
                f.write_str("the compositor dies, the processes end without a word")
            }
            Self::DisplayLost { silent: false } => {
                f.write_str("the compositor dies, the processes say so and end")
            }
            Self::DisplayBack => f.write_str("the compositor is back"),
        }
    }
}

impl fmt::Display for Victim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shown(on) => write!(f, "the process that showed on {on}"),
            Self::Newest => f.write_str("the newest process"),
        }
    }
}

impl fmt::Display for Death {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Killed => "is killed",
            Self::Quits => "quits without a word",
            Self::HangsUp => "hangs up and is killed",
            Self::LeavesOne => "is killed and leaves a process behind",
        })
    }
}

/// The fixed generator of stories.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize % bound
    }

    fn wallpaper(&mut self) -> Wallpaper {
        // Mostly the same one: monitors that show it share a process.
        match self.roll(8) {
            0..=2 => Wallpaper::First,
            3 | 4 => Wallpaper::Second,
            5 | 6 => Wallpaper::Broken,
            _ => Wallpaper::Late,
        }
    }

    /// Some of the monitors, at least one.
    fn some(&mut self, monitors: usize) -> Vec<&'static str> {
        let mask = 1 + self.roll((1 << monitors) - 1);
        let chosen = |index: &usize| mask & (1 << index) != 0;
        (0..monitors)
            .filter(chosen)
            .map(|index| OUTPUTS[index])
            .collect()
    }

    fn victim(&mut self, among: &[&'static str]) -> Victim {
        match self.roll(among.len() + 1) {
            0 => Victim::Newest,
            index => Victim::Shown(among[index - 1]),
        }
    }

    fn death(&mut self) -> Death {
        [
            Death::Killed,
            Death::Quits,
            Death::HangsUp,
            Death::LeavesOne,
        ][self.roll(4)]
    }
}

impl Story {
    const ACTS: usize = 6;

    fn told_by(seed: u64) -> Self {
        // An odd multiplier keeps the states distinct; zero would stay zero.
        let mut dice = Dice((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let monitors = 2 + dice.roll(2);
        let mut story = Self {
            monitors,
            start_up: dice.roll(5),
            lingers: [0, 0, 5][dice.roll(3)],
            early_refusals: dice.roll(4) == 0,
            shared: match dice.roll(8) {
                0 => SharedHealth::Refuses,
                1 => SharedHealth::Late,
                _ => SharedHealth::Shows,
            },
            acts: Vec::new(),
        };
        // Something is on every monitor first.
        for on in &OUTPUTS[..monitors] {
            let wallpaper = [Wallpaper::First, Wallpaper::First, Wallpaper::Second][dice.roll(3)];
            let on = vec![*on];
            let dies = None;
            let act = Act::Choose {
                wallpaper,
                on,
                dies,
            };
            story.acts.push((act, Pause::Passes(0)));
        }
        story.acts.last_mut().unwrap().1 = Pause::Rest;
        let (mut unplugged, mut display_lost) = (false, false);
        for _ in 0..Self::ACTS {
            let on = dice.some(monitors);
            let act = match dice.roll(20) {
                0..=3 => Act::Choose {
                    wallpaper: dice.wallpaper(),
                    on,
                    dies: None,
                },
                4..=7 => {
                    let victim = dice.victim(&on);
                    Act::Choose {
                        wallpaper: dice.wallpaper(),
                        on,
                        dies: Some((victim, dice.death(), dice.roll(14))),
                    }
                }
                8 | 9 => Act::Dies(dice.victim(&on), dice.death()),
                10 => Act::Stop(on),
                11 => Act::Start(on),
                12 | 18 => Act::Recover(on),
                19 => Act::LeftoversEnd,
                13 => Act::Remove(on),
                14 => Act::Volume(on[0], u8::try_from(dice.roll(100)).unwrap()),
                15 | 16 if unplugged => {
                    unplugged = false;
                    Act::PlugAll
                }
                15 | 16 => {
                    unplugged = true;
                    Act::Unplug(on)
                }
                _ if display_lost => {
                    display_lost = false;
                    Act::DisplayBack
                }
                _ => {
                    display_lost = true;
                    let silent = dice.roll(2) == 0;
                    Act::DisplayLost { silent }
                }
            };
            let pause = match dice.roll(8) {
                0 => Pause::Rest,
                1 => Pause::Minutes(1),
                _ => Pause::Passes(dice.roll(16)),
            };
            story.acts.push((act, pause));
        }
        story
    }
}

/// One choice of a person for a monitor that has not been on it since.
struct Choice {
    project: PathBuf,
    /// Revision of the accepted command.
    revision: u64,
    /// The monitor was to show something before it.
    was_on: bool,
}

/// What a person wants of one monitor.
#[derive(Default)]
struct Wish {
    on: bool,
    /// The last one, and those before it back to the one last seen there.
    choices: Vec<Choice>,
    /// `recover` came after the last choice: it brings back what showed last.
    recovered: bool,
}

/// One person at the desktop: gives the commands, remembers them, and looks
/// at the monitors and at the status, never into the manager.
struct Person {
    world: World,
    monitors: &'static [&'static str],
    wishes: std::collections::BTreeMap<&'static str, Wish>,
    /// Accepted commands to show something, by monitor and revision.
    asked: Vec<(&'static str, u64)>,
    display_lost: bool,
}

impl Person {
    fn new(story: &Story) -> Self {
        let mut world = World::new();
        world.start_up.set(story.start_up);
        world.lingers = story.lingers;
        world.early_refusals = story.early_refusals;
        world.sick_groups = story.shared == SharedHealth::Refuses;
        world.late_groups = story.shared == SharedHealth::Late;
        let monitors = &OUTPUTS[..story.monitors];
        let wishes = monitors
            .iter()
            .map(|name| (*name, Wish::default()))
            .collect();
        let mut person = Self {
            world,
            monitors,
            wishes,
            asked: Vec::new(),
            display_lost: false,
        };
        person.report_monitors();
        person
    }

    /// The compositor tells which monitors it has.
    fn report_monitors(&mut self) {
        use crate::manager_runtime::output_registry::server_tests::played::report;
        use wlr_platform::{OutputDescription, OutputTransform, ScaleSource, WatchedOutputs};
        let monitors = if self.display_lost {
            WatchedOutputs::CompositorLost
        } else {
            let plugged = |name: &&&str| !self.world.unplugged.contains(**name);
            let describe = |name: &&str| OutputDescription {
                name: (*name).into(),
                description: None,
                make: None,
                model: None,
                logical: None,
                physical: None,
                scale: 1.0,
                scale_source: ScaleSource::Integer,
                refresh_mhz: None,
                transform: OutputTransform::Normal,
            };
            let plugged = self.monitors.iter().filter(plugged);
            WatchedOutputs::Connected(plugged.map(describe).collect())
        };
        report(self.world.server(), monitors);
    }

    /// Notes the revision of an accepted command.
    fn accepted(&mut self, result: Result<()>) -> Option<u64> {
        result.ok().and_then(|()| self.world.accepted.take())
    }

    fn choose(&mut self, wallpaper: Wallpaper, on: &[&'static str]) {
        let assignment = match wallpaper {
            Wallpaper::First => &self.world.good[0],
            Wallpaper::Second => &self.world.good[1],
            Wallpaper::Broken => &self.world.broken,
            Wallpaper::Late => &self.world.late,
        }
        .clone();
        let result = self.world.assign(&assignment, on);
        let Some(revision) = self.accepted(result) else {
            return;
        };
        for name in on {
            let wish = self.wishes.get_mut(name).unwrap();
            wish.choices.push(Choice {
                project: assignment.project.clone(),
                revision,
                was_on: wish.on,
            });
            wish.on = true;
            wish.recovered = false;
            self.asked.push((name, revision));
        }
    }

    fn start(&mut self, on: &[&'static str]) {
        let result = self.world.command(Request::Start {
            outputs: some_outputs(on),
        });
        let Some(revision) = self.accepted(result) else {
            return;
        };
        for name in on {
            let wish = self.wishes.get_mut(name).unwrap();
            if !wish.choices.is_empty() {
                wish.on = true;
                self.asked.push((name, revision));
            }
        }
    }

    fn act(&mut self, act: &Act) {
        match act {
            Act::Choose {
                wallpaper,
                on,
                dies: None,
            } => self.choose(*wallpaper, on),
            Act::Choose {
                wallpaper,
                on,
                dies: Some((victim, death, after)),
            } => {
                let started = self.world.births;
                let shown = self.shown_by(*victim);
                self.world.deaf.extend(shown);
                self.choose(*wallpaper, on);
                for _ in 0..*after {
                    self.world.step();
                }
                let dying = shown.or_else(|| match victim {
                    Victim::Shown(_) => None,
                    Victim::Newest => self.newest(started),
                });
                self.kill(dying, *death);
            }
            Act::Dies(victim, death) => {
                let dying = self.shown_by(*victim).or_else(|| match victim {
                    Victim::Shown(_) => None,
                    Victim::Newest => self.newest(0),
                });
                self.kill(dying, *death);
            }
            Act::Stop(on) => {
                let result = self.world.stop(on);
                if self.accepted(result).is_some() {
                    for name in on {
                        self.wishes.get_mut(name).unwrap().on = false;
                    }
                }
            }
            Act::Start(on) => self.start(on),
            Act::Recover(on) => {
                let outputs = some_outputs(on);
                let result = self.world.command(Request::Recover { outputs });
                // One that finds nothing to do answers with no event of its own.
                if self.accepted(result).is_some() {
                    for name in on {
                        let wish = self.wishes.get_mut(name).unwrap();
                        wish.on = !wish.choices.is_empty();
                        wish.recovered = wish.on;
                    }
                }
            }
            Act::LeftoversEnd => self.world.leftovers_end(),
            Act::Remove(on) => {
                let result = self.world.remove(on);
                if self.accepted(result).is_some() {
                    for name in on {
                        self.wishes.insert(name, Wish::default());
                    }
                }
            }
            Act::Volume(on, volume) => {
                if self.world.server().desired.contains_key(*on) {
                    let _ = self.world.volume(on, *volume);
                }
            }
            Act::Unplug(on) => {
                for name in on {
                    self.world.unplug(name);
                }
                self.report_monitors();
            }
            Act::PlugAll => {
                for name in self.monitors {
                    self.world.plug(name);
                }
                self.report_monitors();
            }
            Act::DisplayLost { silent } => {
                self.display_lost = true;
                self.report_monitors();
                self.world.lose_display(*silent);
            }
            Act::DisplayBack => {
                self.display_lost = false;
                self.report_monitors();
            }
        }
    }

    fn shown_by(&self, victim: Victim) -> Option<u32> {
        match victim {
            Victim::Shown(on) => self.world.picture(on).map(|(pid, _)| *pid),
            Victim::Newest => None,
        }
    }

    /// The living process started last, not before `started` others.
    fn newest(&self, started: usize) -> Option<u32> {
        let living = self.world.processes.iter();
        living
            .filter(|(_, process)| !process.ended && process.order >= started)
            .max_by_key(|(_, process)| process.order)
            .map(|(pid, _)| *pid)
    }

    fn kill(&mut self, dying: Option<u32>, death: Death) {
        let Some(pid) = dying.filter(|pid| !self.world.processes[pid].ended) else {
            return;
        };
        match death {
            Death::Killed => self.world.end(pid, rustix::process::Signal::KILL),
            Death::Quits => self.world.end(pid, rustix::process::Signal::TERM),
            Death::LeavesOne => {
                self.world.leave_one_behind(pid);
                self.world.end(pid, rustix::process::Signal::KILL);
            }
            Death::HangsUp => {
                let (silent, _) = UnixStream::pair().unwrap();
                self.world.processes.get_mut(&pid).unwrap().peer = silent;
                self.world.step();
                self.world.end(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// Lets the desktop run, and sees every picture that comes.
    fn pause(&mut self, pause: Pause, what: &str) {
        let launches = self.world.launches;
        match pause {
            Pause::Passes(passes) => {
                for _ in 0..passes {
                    self.world.step();
                }
            }
            Pause::Rest => {
                self.world.rest(what);
            }
            Pause::Minutes(minutes) => self.world.minutes(minutes, what),
        }
        if self.display_lost {
            assert_eq!(
                self.world.launches, launches,
                "{what}: a process started without a compositor"
            );
            // One that was just starting finds no compositor either.
            self.world.lose_display(false);
        }
        self.see();
    }

    /// A choice that came to show is what a refusal goes back to.
    fn see(&mut self) {
        let mut wishes = std::mem::take(&mut self.wishes);
        for (name, wish) in &mut wishes {
            let shown = |choice: &Choice| {
                matches!(
                    self.end_of(name, choice.revision),
                    Some((TransactionPhase::Committed, _))
                )
            };
            if let Some(index) = wish.choices.iter().rposition(shown) {
                wish.choices.drain(..index);
                wish.choices[0].was_on = true;
            }
        }
        self.wishes = wishes;
    }

    /// How change `revision` of `output` ended, as a client reads it: the
    /// first event of the output that is not older.
    fn end_of(
        &self,
        output: &str,
        revision: u64,
    ) -> Option<(TransactionPhase, Option<RejectedCode>)> {
        let mut events = self.world.fixture.server.events.iter();
        events.find_map(|event| match event {
            Event::Transaction {
                output: name,
                phase,
                revision: ended,
                code,
                ..
            } if name == output && *ended >= revision => Some((*phase, *code)),
            _ => None,
        })
    }

    fn status(&mut self) -> Vec<OutputStatus> {
        let status = self.world.server().wire_status(&mut Default::default());
        status.outputs
    }

    /// Every monitor shows what was chosen last, or the person can tell why
    /// not. While the desktop is not whole a promise is an answer too; once
    /// it is (`at_last`), what was promised must have come.
    fn look(&mut self, at_last: bool, what: &str) {
        for output in self.status() {
            let Some(wish) = self.wishes.get(output.name.as_str()) else {
                continue;
            };
            let away = self.display_lost || self.world.unplugged.contains(&output.name);
            let picture = self.world.picture(&output.name);
            let picture = picture.map(|(_, project)| project);
            let shared = !self.world.sick_groups && !self.world.late_groups;
            let showable = shared
                && wish.choices.last().is_none_or(|last| {
                    last.project != self.world.late.project
                        && last.project != self.world.broken.project
                });
            let refused = wish.choices.last().is_some_and(|last| {
                // The status forgets a refusal with the next success.
                let told = matches!(
                    self.end_of(&output.name, last.revision),
                    Some((
                        _,
                        Some(RejectedCode::ActivationFailed | RejectedCode::ActivationTimeout)
                    ))
                );
                let status = output.last_rejected.as_ref();
                told || status.is_some_and(|rejected| rejected.revision >= last.revision)
            });
            let scene = Scene {
                away,
                at_last,
                showable,
                refused,
            };
            if let Err(wrong) = judge(wish, &output, picture, scene) {
                let when = if at_last { "at last" } else { "at rest" };
                panic!(
                    "{what}{when} {} {wrong}: {}",
                    output.name,
                    in_brief(&output, picture)
                );
            }
        }
    }

    /// Whatever happened, a person can set it right: nothing is broken any
    /// more, one wallpaper goes to every monitor, and `recover` to those that
    /// ask for it. All show it, from one process if it never refused.
    fn set_right(&mut self, what: &str) {
        let shares = !self.world.sick_groups && !self.world.late_groups;
        self.world.sick_groups = false;
        self.world.late_groups = false;
        self.act(&Act::LeftoversEnd);
        self.pause(Pause::Rest, what);
        let what = format!("{what}  then the first wallpaper on every monitor");
        self.choose(Wallpaper::First, self.monitors);
        self.pause(Pause::Minutes(2), &what);
        if self.status().iter().any(|output| output.recovery.is_some()) {
            self.act(&Act::Recover(self.monitors.to_vec()));
            self.pause(Pause::Minutes(2), &what);
        }
        self.look(true, &what);
        let first = self.world.good[0].project.clone();
        let mut processes = std::collections::BTreeSet::new();
        for name in self.monitors {
            let (pid, project) = self
                .world
                .picture(name)
                .unwrap_or_else(|| panic!("{what}: {name} stays dark"));
            assert_eq!(*project, first, "{what}: {name}");
            processes.insert(*pid);
        }
        assert!(
            !shares || processes.len() == 1,
            "{what}: {} processes for one wallpaper",
            processes.len()
        );
    }

    /// Every accepted command to show something was answered once, as the
    /// window that gave it waits for.
    fn answers(&mut self, what: &str) {
        self.world.server().settle_transactions();
        let mut ends = std::collections::BTreeSet::new();
        for event in self.world.server().events.iter() {
            if let Event::Transaction {
                output, revision, ..
            } = event
            {
                assert!(
                    ends.insert((output, revision)),
                    "{what}at last {output} is told of change {revision} again"
                );
            }
        }
        for (name, revision) in &self.asked {
            let answered = self.end_of(name, *revision).is_some();
            assert!(
                answered,
                "{what}at last nobody tells how change {revision} of {name} ended"
            );
        }
    }
}

fn some_outputs(names: &[&str]) -> Option<OutputSet> {
    let names = names.iter().map(|name| (*name).to_owned()).collect();
    Some(OutputSet::new(names).unwrap())
}

/// What a person can read about one monitor.
fn in_brief(output: &OutputStatus, picture: Option<&PathBuf>) -> String {
    let name = |path: &std::path::Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.trim_start_matches("project-").to_owned()
    };
    let rejected = output.last_rejected.as_ref();
    let rejected = rejected.map(|last| (name(last.project.as_ref()), &last.message));
    let restart = output.process.as_ref().map(|process| &process.restart);
    format!(
        "on it {:?}; stage {:?}, enabled {}, connected {}, desired {:?}, transition {:?}, recovery {:?}, \
         last failure {:?}, rejected {rejected:?}, restart {restart:?}",
        picture.map(|path| name(path)),
        output.stage,
        output.enabled,
        output.connected,
        output
            .desired
            .as_ref()
            .map(|wanted| name(wanted.project.as_ref())),
        output.transition,
        output.recovery,
        output.last_failure,
    )
}

/// How the desktop is when a person looks at a monitor.
struct Scene {
    /// The monitor or the compositor is away.
    away: bool,
    /// All is back and every wait is over.
    at_last: bool,
    /// Nothing keeps a process from showing what was chosen.
    showable: bool,
    /// The person was told that the last choice was refused.
    refused: bool,
}

/// What is wrong with one monitor, in the eyes of a person who has `wish`.
fn judge(
    wish: &Wish,
    output: &OutputStatus,
    picture: Option<&PathBuf>,
    scene: Scene,
) -> std::result::Result<(), String> {
    use wlr_control::protocol::Stage;
    let Scene {
        away,
        at_last,
        showable,
        refused,
    } = scene;
    let last = wish.choices.last().filter(|_| wish.on);
    if [&output.last_failure, &output.recovery]
        .into_iter()
        .flatten()
        .filter_map(|problem| problem.message.as_deref())
        .any(|message| message.contains("launches stopped"))
    {
        return Err("was given processes until the last defence".into());
    }
    if let Some(picture) = picture {
        let earlier = wish.choices.iter().any(|choice| choice.project == *picture);
        let Some(last) = last else {
            return if at_last {
                Err("shows a wallpaper nobody wants there".into())
            } else {
                Ok(())
            };
        };
        // One that waits for the proof of an old end asks for `recover` and
        // shows on.
        if at_last && output.stage != Stage::Active && output.recovery.is_none() {
            return Err("shows a wallpaper, and its status denies it".into());
        }
        return if *picture == last.project
            || !at_last
            || (earlier && (refused || wish.recovered || output.recovery.is_some()))
        {
            Ok(())
        } else {
            Err("shows an older wallpaper and does not say why".into())
        };
    }
    if output.stage == Stage::Active && !away {
        return Err("is dark, and its status says that it shows".into());
    }
    let back_to_nothing = refused && wish.choices.iter().any(|choice| !choice.was_on);
    let promised = output.transition.is_some()
        || output.last_failure.is_some()
        || matches!(
            output.stage,
            Stage::PreparingContent | Stage::Preparing | Stage::Prepared | Stage::Activating
        );
    if last.is_none()
        || back_to_nothing
        || output.recovery.is_some()
        || (!at_last && (away || promised))
        // It cannot be shown, and the failure says so.
        || (!showable && output.last_failure.is_some())
    {
        Ok(())
    } else if promised {
        Err("is dark and waits for what never comes".into())
    } else {
        Err("is dark and does not say why".into())
    }
}

/// Lives through `story` and panics where a person would complain.
fn live_through(story: &Story) {
    let what = format!("{story}");
    let mut person = Person::new(story);
    for (act, pause) in &story.acts {
        person.act(act);
        person.pause(*pause, &what);
        if !matches!(pause, Pause::Passes(_)) {
            person.look(false, &what);
        }
    }
    person.act(&Act::PlugAll);
    person.act(&Act::DisplayBack);
    person.pause(Pause::Minutes(4), &what);
    person.look(true, &what);
    person.answers(&what);
    person.set_right(&what);
}

fn complaint(story: &Story) -> Option<String> {
    let lived = std::panic::catch_unwind(|| live_through(story));
    lived.err().map(|panic| {
        let text = panic.downcast_ref::<String>().cloned();
        text.or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).into()))
            .unwrap_or_default()
    })
}

/// The same complaint from fewer acts, for whoever has to understand it.
fn shorten(mut story: Story) -> (Story, String) {
    let mut said = complaint(&story).expect("a story that goes wrong");
    let mut index = 0;
    while index < story.acts.len() {
        let mut shorter = story.clone();
        shorter.acts.remove(index);
        if let Some(complaint) = complaint(&shorter) {
            (story, said) = (shorter, complaint);
        } else {
            index += 1;
        }
    }
    (story, said)
}

/// The first three hundred stories that go wrong today, by the complaint; the
/// tests below that should panic tell each defect in the fewest steps. What
/// repairs a story takes it out: [`tell`] asks for it.
const KNOWN: &[(&str, &[u64])] = &[
    (
        "nobody tells how a change ended whose shared process never got ready",
        &[11, 32, 72, 74, 128, 131, 155, 199, 202, 204, 233, 243],
    ),
    (
        "a monitor stays dark: its launch or restart is lost when the plan of its process changes",
        &[15, 161, 215],
    ),
    (
        "a monitor keeps the older wallpaper: the newer one is never launched",
        &[52, 126, 205],
    ),
    (
        "the status calls a monitor stopped that went over into a shared process and shows",
        &[180, 256],
    ),
];

/// Lives through the stories of `seeds` and complains about all at once: one
/// that goes wrong does not hide the next.
fn tell(seeds: std::ops::Range<u64>) {
    let known: std::collections::BTreeSet<u64> = KNOWN
        .iter()
        .flat_map(|(_, seeds)| *seeds)
        .copied()
        .collect();
    let (mut wrong, mut repaired) = (Vec::new(), Vec::new());
    for seed in seeds {
        let story = Story::told_by(seed);
        match (complaint(&story), known.contains(&seed)) {
            (Some(said), false) => {
                let (_, shortest) = shorten(story);
                eprintln!("storm seed {seed}: {said}\nin short: {shortest}");
                wrong.push(seed);
            }
            (None, true) => repaired.push(seed),
            _ => {}
        }
    }
    assert!(
        wrong.is_empty() && repaired.is_empty(),
        "stories that go wrong: {wrong:?}; repaired, to be taken out of KNOWN: {repaired:?}"
    );
}

/// `acts` with nothing out of the ordinary around them.
fn story(monitors: usize, acts: Vec<(Act, Pause)>) -> Story {
    Story {
        monitors,
        start_up: 3,
        lingers: 0,
        early_refusals: false,
        shared: SharedHealth::Shows,
        acts,
    }
}

fn choose(wallpaper: Wallpaper, on: &[&'static str]) -> Act {
    Act::Choose {
        wallpaper,
        on: on.to_vec(),
        dies: None,
    }
}

/// A monitor comes back to what was chosen for it: to what it showed, to
/// another wallpaper chosen meanwhile, and after its process died.
#[test]
fn a_monitor_that_comes_back_shows_its_wallpaper() {
    let meanwhile = [
        Act::Volume("B", 40),
        choose(Wallpaper::Second, &["B"]),
        choose(Wallpaper::Second, &["A", "B"]),
        Act::Dies(Victim::Newest, Death::Killed),
        Act::Dies(Victim::Newest, Death::Quits),
    ];
    for together in [false, true] {
        for act in &meanwhile {
            let other = if together {
                Wallpaper::First
            } else {
                Wallpaper::Second
            };
            live_through(&story(
                2,
                vec![
                    (choose(Wallpaper::First, &["B"]), Pause::Rest),
                    (choose(other, &["A"]), Pause::Rest),
                    (Act::Unplug(vec!["B"]), Pause::Rest),
                    (act.clone(), Pause::Minutes(1)),
                    (Act::PlugAll, Pause::Rest),
                ],
            ));
        }
    }
}

/// The three share a process. A gets another wallpaper, whose process leaves
/// one behind: A still shows, but needs `recover`. What is done to C then
/// takes nothing from A or B.
#[test]
fn a_neighbour_is_rebuilt_while_a_member_shows() {
    let neighbour = [
        Act::Volume("C", 41),
        choose(Wallpaper::Second, &["C"]),
        Act::Stop(vec!["C"]),
        Act::Remove(vec!["C"]),
    ];
    for act in &neighbour {
        live_through(&story(
            3,
            vec![
                (choose(Wallpaper::First, &OUTPUTS), Pause::Rest),
                (choose(Wallpaper::Late, &["A"]), Pause::Passes(5)),
                (
                    Act::Dies(Victim::Newest, Death::LeavesOne),
                    Pause::Minutes(1),
                ),
                (act.clone(), Pause::Minutes(1)),
            ],
        ));
    }
}

/// Two monitors show the same wallpaper on their own, and the process they
/// could share never gets ready. Half an hour later no process has started
/// but the few that tried.
#[test]
fn a_shared_process_that_is_always_late_is_not_tried_for_ever() {
    let mut late = story(2, Vec::new());
    late.shared = SharedHealth::Late;
    let what = late.to_string();
    let mut person = Person::new(&late);
    person.choose(Wallpaper::First, &["A"]);
    person.pause(Pause::Rest, &what);
    person.choose(Wallpaper::First, &["B"]);
    person.pause(Pause::Minutes(5), &what);
    person.act(&Act::Volume("A", 42));
    person.pause(Pause::Minutes(5), &what);
    let tried = person.world.launches;
    person.pause(Pause::Minutes(20), &what);
    assert_eq!(person.world.launches, tried, "nobody asked for more");
    assert!(
        tried <= 8,
        "{tried} processes for two commands and a volume"
    );
    person.look(true, &what);
}

/// The monitors go away in the middle of a change, and no process is left on
/// them: they come back to a launch that waits for them.
///
/// A known defect: the launch does not learn of the monitors from the watch,
/// only from a process on them.
#[test]
#[should_panic(expected = "is dark and waits for what never comes")]
fn monitors_without_a_process_come_back_to_their_change() {
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (choose(Wallpaper::First, &OUTPUTS), Pause::Passes(1)),
            (Act::Unplug(OUTPUTS.to_vec()), Pause::Passes(11)),
            (Act::Stop(vec!["A", "C"]), Pause::Passes(5)),
            (Act::Start(OUTPUTS.to_vec()), Pause::Passes(5)),
            (choose(Wallpaper::Broken, &["B", "C"]), Pause::Passes(2)),
            (choose(Wallpaper::Broken, &["A", "C"]), Pause::Passes(5)),
            (Act::Start(OUTPUTS.to_vec()), Pause::Passes(6)),
        ],
    );
    told.start_up = 4;
    live_through(&told);
}

/// While the monitors are away the plan takes A out of the process it shared
/// with B. The next process of B takes nothing from A.
///
/// A known defect: it ends the process that A still counted on, and nobody
/// launches another for A.
#[test]
#[should_panic(expected = "is dark and waits for what never comes")]
fn a_monitor_that_left_its_neighbour_while_away_comes_back() {
    let both = ["A", "B"];
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::Second, &["B"]), Pause::Rest),
            (Act::Stop(vec!["B"]), Pause::Passes(17)),
            (choose(Wallpaper::Second, &both), Pause::Passes(3)),
            (Act::Unplug(both.to_vec()), Pause::Passes(5)),
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::Broken, &["A"]), Pause::Passes(6)),
            (choose(Wallpaper::Second, &both), Pause::Passes(7)),
        ],
    );
    told.start_up = 4;
    live_through(&told);
}

/// The process that showed dies while the monitors are away and a shared one
/// waits for them.
///
/// A known defect: the launch goes with the dead process.
#[test]
#[should_panic(expected = "is dark and does not say why")]
fn a_death_while_the_monitors_are_away_loses_no_launch() {
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::Second, &["B"]), Pause::Rest),
            (choose(Wallpaper::First, &["A", "B"]), Pause::Passes(3)),
            (Act::Unplug(vec!["A", "B"]), Pause::Passes(5)),
            (Act::Dies(Victim::Newest, Death::Killed), Pause::Passes(1)),
        ],
    );
    told.start_up = 1;
    live_through(&told);
}

/// The process that A and B share dies and leaves one behind. Before that one
/// is gone A gets another wallpaper: B still gets its own back.
///
/// A known defect: the restart belongs to the shared process, which is not in
/// the plan any more, and B stays dark.
#[test]
#[should_panic(expected = "is dark and waits for what never comes")]
fn a_neighbour_that_leaves_takes_no_restart_with_it() {
    live_through(&story(
        2,
        vec![
            (choose(Wallpaper::First, &["A", "B"]), Pause::Rest),
            (Act::Dies(Victim::Newest, Death::LeavesOne), Pause::Rest),
            (choose(Wallpaper::Second, &["A"]), Pause::Rest),
        ],
    ));
}

/// B and C share a process, then A and B another one.
///
/// A known defect: B shows, and its status says that it is stopped.
#[test]
#[should_panic(expected = "shows a wallpaper, and its status denies it")]
fn a_monitor_that_changes_its_process_is_told_to_show() {
    live_through(&story(
        3,
        vec![
            (choose(Wallpaper::Second, &["B", "C"]), Pause::Rest),
            (choose(Wallpaper::First, &["A", "B"]), Pause::Rest),
        ],
    ));
}

/// A shared process that shows nothing in time ends the change.
///
/// A known defect: no event tells so, and the window that asked waits.
#[test]
#[should_panic(expected = "nobody tells how change")]
fn a_change_that_was_too_late_is_answered() {
    live_through(&story(
        2,
        vec![(choose(Wallpaper::Late, &["A", "B"]), Pause::Rest)],
    ));
}

/// Commands of a person, deaths of processes at any step of a change,
/// monitors and compositors that go and come, in an order fixed by the seed.
/// Launches end, every monitor shows what was chosen last, or says why not.
#[test]
fn no_story_leaves_a_monitor_dark_without_a_word() {
    tell(0..12);
}

/// The same for many stories: `WLR_STORM_FIRST` and `WLR_STORM_SEEDS` choose
/// them.
#[test]
#[ignore = "long: half a second a story"]
fn many_stories_leave_no_monitor_dark_without_a_word() {
    let number = |name, otherwise| {
        let text = std::env::var(name).ok();
        text.map_or(otherwise, |text| text.parse::<u64>().expect(name))
    };
    let first = number("WLR_STORM_FIRST", 0);
    tell(first..first + number("WLR_STORM_SEEDS", 300));
}
