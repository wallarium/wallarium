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
    /// Every process that shows it soon runs out of [`Story::shortage`].
    Heavy,
}

/// What an edit of the document changes in a wallpaper that stays chosen.
#[derive(Clone, Copy, Debug)]
enum Edit {
    /// Its frame rate: the wallpaper is the same.
    FrameRate,
    /// How it fills the monitor: that is another picture.
    Fit,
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
    /// It runs out of something, says so and exits.
    RunsOut(Shortage),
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
    /// The newest process is killed this many passes after the command.
    StartAndDies(Vec<&'static str>, usize),
    Edit(Edit, Vec<&'static str>),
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
    /// The memory does not hold two processes at once.
    scarce: bool,
    /// What the heavy wallpaper runs out of.
    shortage: Shortage,
    acts: Vec<(Act, Pause)>,
}

impl fmt::Display for Story {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let monitors = OUTPUTS[..self.monitors].join(", ");
        writeln!(
            f,
            "monitors {monitors}; a process speaks after {} passes and exits {} passes after its goodbye; \
             the heavy wallpaper {}{}{}{}",
            self.start_up,
            self.lingers,
            self.shortage,
            if self.scarce {
                "; the memory holds one process, not two"
            } else {
                ""
            },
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
                    Wallpaper::Heavy => "the heavy wallpaper",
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
            Self::StartAndDies(on, after) => write!(
                f,
                "start {}; {after} passes later the newest process is killed",
                on.join(", ")
            ),
            Self::Edit(Edit::FrameRate, on) => {
                write!(f, "edit the frame rate of {}", on.join(", "))
            }
            Self::Edit(Edit::Fit, on) => write!(f, "edit the fit of {}", on.join(", ")),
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

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Memory => "runs out of memory",
            Self::VideoMemory => "runs out of video memory",
            Self::Device => "loses the graphics device",
        })
    }
}

impl fmt::Display for Death {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RunsOut(shortage) => return shortage.fmt(f),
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
        match self.roll(9) {
            0..=2 => Wallpaper::First,
            3 | 4 => Wallpaper::Second,
            5 | 6 => Wallpaper::Broken,
            7 => Wallpaper::Heavy,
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
            Death::RunsOut(self.shortage()),
        ][self.roll(5)]
    }

    fn shortage(&mut self) -> Shortage {
        [Shortage::Memory, Shortage::VideoMemory, Shortage::Device][self.roll(3)]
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
            // By dice of its own: the acts of a seed stay the same.
            scarce: Dice((seed + 1).wrapping_mul(0xd1b5_4a32_d192_ed03)).roll(6) == 0,
            shortage: dice.shortage(),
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
            let act = match dice.roll(24) {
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
                20 | 21 => Act::StartAndDies(on, dice.roll(4)),
                22 => Act::Edit(Edit::FrameRate, on),
                23 => Act::Edit(Edit::Fit, on),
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
#[derive(Debug)]
struct Choice {
    project: PathBuf,
    /// Revision of the accepted command.
    revision: u64,
    /// The monitor was to show something before it.
    was_on: bool,
    /// The picture was there already, or how many had come to all monitors.
    came_after: Option<usize>,
}

/// What a person wants of one monitor.
#[derive(Debug, Default)]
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
    /// Monitors where the manager had given up before the frame rate was
    /// edited: the edit asks for no other try.
    given_up: Vec<String>,
}

impl Person {
    fn new(story: &Story) -> Self {
        let mut world = World::new();
        world.start_up.set(story.start_up);
        world.lingers = story.lingers;
        world.early_refusals = story.early_refusals;
        world.sick_groups = story.shared == SharedHealth::Refuses;
        world.late_groups = story.shared == SharedHealth::Late;
        world.shortage = story.shortage;
        if story.scarce {
            world.run_short();
        }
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
            given_up: Vec::new(),
        };
        person.report_monitors();
        // The service knows its monitors before anybody can give a command: a
        // wallpaper for the only one it knows would be one for all.
        person.world.step();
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
            Wallpaper::Heavy => &self.world.heavy,
        }
        .clone();
        let came_after = self.came_after(on, |_| assignment.project.clone());
        let result = self.world.assign(&assignment, on);
        let Some(revision) = self.accepted(result) else {
            return;
        };
        for (name, came_after) in on.iter().zip(came_after) {
            let wish = self.wishes.get_mut(name).unwrap();
            wish.choices.push(Choice {
                project: assignment.project.clone(),
                revision,
                was_on: wish.on,
                came_after,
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

    /// An edit keeps what the window shows as chosen, which after a refusal is
    /// not what was chosen last.
    fn edit(&mut self, edit: Edit, on: &[&'static str]) {
        let mut on = on.to_vec();
        on.retain(|name| self.world.server().desired.contains_key(*name));
        if on.is_empty() {
            return;
        }
        // A refused choice leaves a monitor that was off as it was. Any other one
        // that is off now went off by itself, and the person still wants it on.
        for output in self.status() {
            let name = output.name.as_str();
            let refused = self.wishes.get(name).is_some_and(|wish| {
                let last = wish.choices.last();
                wish.choices.iter().any(|choice| !choice.was_on)
                    && last.is_some_and(|last| self.refused_since(name, last.revision))
            });
            if refused && !output.enabled {
                self.wishes.get_mut(name).unwrap().on = false;
            }
        }
        if matches!(edit, Edit::FrameRate) {
            self.given_up = self.given_up_on(&on);
        }
        let chosen = |name: &str| self.world.fixture.server.desired[name].project.clone();
        let projects: Vec<_> = on.iter().map(|name| chosen(name)).collect();
        let came_after = self.came_after(&on, chosen);
        let result = self.world.edit(&on, |assignment| match edit {
            Edit::FrameRate => assignment.fps = if assignment.fps == 24 { 30 } else { 24 },
            Edit::Fit => {
                use wlr_control::protocol::Fit;
                assignment.fit = match assignment.fit {
                    Fit::Contain => Fit::Stretch,
                    _ => Fit::Contain,
                };
            }
        });
        let Some(revision) = self.accepted(result) else {
            return;
        };
        for ((name, project), came_after) in on.into_iter().zip(projects).zip(came_after) {
            let wish = self.wishes.get_mut(name).unwrap();
            if !wish.on {
                // It is kept for later: only a choice or `start` starts what
                // the person has stopped.
                continue;
            }
            wish.choices.push(Choice {
                project,
                revision,
                was_on: wish.on,
                came_after,
            });
            wish.recovered = false;
            self.asked.push((name, revision));
        }
    }

    /// The monitors among `on` where nothing starts until the person asks. One
    /// that waits for the end of an old process starts by itself.
    fn given_up_on(&mut self, on: &[&'static str]) -> Vec<String> {
        let mut outputs = self.status();
        outputs.retain(|output| {
            let ending = output.recovery.as_ref();
            on.contains(&output.name.as_str())
                && output.enabled
                && output.launches_stopped()
                && ending.is_none_or(|problem| problem.code != ProblemCode::CleanupUnconfirmed)
                && self.world.picture(&output.name).is_none()
        });
        outputs.into_iter().map(|output| output.name).collect()
    }

    /// Nothing but time passes any more: processes stop starting.
    fn launches_end(&mut self, what: &str) {
        // Ten failures within an hour are the most, and each pause takes one.
        const MINUTES: usize = 15;
        for _ in 0..MINUTES {
            let before = self.world.launches;
            self.pause(Pause::Minutes(1), what);
            if self.world.launches == before {
                return;
            }
        }
        panic!("{what}at last processes still start after {MINUTES} minutes");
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
            Act::StartAndDies(on, after) => {
                self.start(on);
                for _ in 0..*after {
                    self.world.step();
                }
                self.kill(self.newest(0), Death::Killed);
            }
            Act::Edit(edit, on) => self.edit(*edit, on),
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
            Death::RunsOut(shortage) => {
                self.world.run_out(pid, shortage);
            }
            Death::Quits => self.world.end(pid, rustix::process::Signal::TERM),
            Death::LeavesOne => {
                self.world.leave_one_behind(pid);
                self.world.end(pid, rustix::process::Signal::KILL);
            }
            Death::HangsUp => {
                let (silent, _) = UnixStream::pair().unwrap();
                let process = self.world.processes.get_mut(&pid).unwrap();
                process.peer = silent;
                process.hung_up = true;
                self.world.step();
                self.world.end(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// Lets the desktop run, and sees every picture that comes.
    fn pause(&mut self, pause: Pause, what: &str) {
        self.complaints(what);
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
        for name in std::mem::take(&mut self.given_up) {
            let mut outputs = self.status().into_iter();
            let output = outputs.find(|output| output.name == name).unwrap();
            assert!(
                output.launches_stopped() && self.world.picture(&name).is_none(),
                "{what}an edit of the frame rate starts {name} again: {}",
                in_brief(&output, None)
            );
        }
        self.see();
        self.complaints(what);
    }

    /// What a person saw in passing.
    fn complaints(&self, what: &str) {
        let World {
            denied, unshown, ..
        } = &self.world;
        assert!(denied.is_empty(), "{what}a command is denied: {denied:?}");
        assert!(unshown.is_empty(), "{what}{unshown:?}");
    }

    /// Monitors that lost their picture on the way, and for how long. Asked at
    /// the end: by then each is back or never comes.
    fn darkness(&self, what: &str) {
        let darkened = self.world.darkened.iter();
        let darkened: Vec<_> = darkened.map(ToString::to_string).collect();
        assert!(
            darkened.is_empty(),
            "{what}went dark: {}",
            darkened.join("; ")
        );
    }

    /// [`Choice::came_after`] for each of `on`, before the command is given.
    fn came_after(&self, on: &[&str], project: impl Fn(&str) -> PathBuf) -> Vec<Option<usize>> {
        let there = |name: &&str| {
            let project = project(name);
            let picture = self.world.picture(name).map(|(_, project)| project);
            // The manager has not seen yet that this one is gone.
            let mut gone = self.world.just_gone.iter();
            let there =
                picture == Some(&project) || gone.any(|(on, last)| on == name && *last == project);
            (!there).then_some(self.world.presented.len())
        };
        on.iter().map(there).collect()
    }

    /// A choice that came to show is what a refusal goes back to.
    fn see(&mut self) {
        let mut wishes = std::mem::take(&mut self.wishes);
        for (name, wish) in &mut wishes {
            for choice in &wish.choices {
                let committed = self.world.fixture.server.events.iter().any(|event| {
                    matches!(event, Event::Transaction {
                        output,
                        phase: TransactionPhase::Committed,
                        revision,
                        ..
                    } if output == name && *revision == choice.revision)
                });
                let came = choice.came_after.is_none_or(|before| {
                    let mut later = self.world.presented[before..].iter();
                    later.any(|(on, project)| on == name && *project == choice.project)
                }) || {
                    // The old picture still lies under the one that is leaving.
                    let mut there = self.world.pictures.get(*name).into_iter().flatten();
                    there.any(|(_, project)| *project == choice.project)
                };
                if committed && !came {
                    let revision = choice.revision;
                    let what = format!("{name}: change {revision} is said to show and never did");
                    self.world.unshown.push(what);
                }
            }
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

    /// Every end of a change of `output` a client read, in order.
    fn told(&self, output: &str) -> String {
        let events = self.world.fixture.server.events.iter();
        let ends = events.filter_map(|event| match event {
            Event::Transaction {
                output: name,
                phase,
                revision,
                code,
                ..
            } if name == output => Some(format!("{revision} {phase:?} {code:?}")),
            _ => None,
        });
        ends.collect::<Vec<_>>().join(", ")
    }

    /// A client read that change `revision` of `output`, or a later one, was
    /// refused.
    fn refused_since(&self, output: &str, revision: u64) -> bool {
        self.world.fixture.server.events.iter().any(|event| {
            matches!(event, Event::Transaction {
                output: name,
                revision: ended,
                code: Some(RejectedCode::ActivationFailed | RejectedCode::ActivationTimeout),
                ..
            } if name == output && *ended >= revision)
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
                        && last.project != self.world.heavy.project
                        && last.project != self.world.broken.project
                });
            let refused = wish.choices.last().is_some_and(|last| {
                // The status forgets a refusal with the next success. A
                // `start` during the change takes its answer over.
                let told = self.refused_since(&output.name, last.revision);
                let status = output.last_rejected.as_ref();
                told || status.is_some_and(|rejected| rejected.revision >= last.revision)
            });
            let scene = Scene {
                away,
                at_last,
                showable,
                refused,
                ran_out: self.world.ran_out,
            };
            if let Err(wrong) = judge(wish, &output, picture, scene) {
                let when = if at_last { "at last" } else { "at rest" };
                panic!(
                    "{what}{when} {} {wrong}: {}; told {}; wished {wish:?}",
                    output.name,
                    in_brief(&output, picture),
                    self.told(&output.name)
                );
            }
        }
    }

    /// Whatever happened, a person can set it right: nothing is broken any
    /// more, one wallpaper goes to every monitor, and `recover` to those that
    /// ask for it. All show it, from one process if it never refused and there
    /// is memory for it beside the pictures.
    fn set_right(&mut self, what: &str) {
        let shares = !self.world.sick_groups && !self.world.late_groups && !self.world.scarce;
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
                "{what}at last nobody tells how change {revision} of {name} ended; told {}",
                self.told(name)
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
    /// A process ran out of something on the way.
    ran_out: bool,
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
        ran_out,
    } = scene;
    let last = wish.choices.last().filter(|_| wish.on);
    // The status is asked what it says, not believed: only the person switches a
    // monitor off, or a refusal of what was chosen for one that was off.
    let back_to_off = refused && wish.choices.iter().any(|choice| !choice.was_on);
    if at_last && last.is_some() && !output.enabled && !back_to_off {
        return Err("is switched off, and nobody did that".into());
    }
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
        let known = output.desired.as_ref();
        if at_last && known.is_none_or(|known| *picture != *known.project) {
            return Err("shows a wallpaper that its status has forgotten".into());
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
        // The manager gave it up for what the process ran out of, and says so.
        || (ran_out && output.launches_stopped() && output.last_failure.is_some())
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
    let monitors = person.monitors;
    changes::follow(person.world.server(), monitors);
    person.world.settles = true;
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
    person.launches_end(&what);
    person.darkness(&what);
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

/// What a complaint is about: its last line without the monitors and numbers.
fn kind(said: &str) -> String {
    let last = said.trim_end().lines().last().unwrap_or_default();
    let about = last.split([')', '{']).next().unwrap_or_default();
    let words = about.split_whitespace();
    let named = |word: &&str| {
        let word = word.trim_matches(|sign: char| !sign.is_alphanumeric());
        !OUTPUTS.contains(&word) && !word.starts_with("project-") && word.parse::<u64>().is_err()
    };
    words.filter(named).collect::<Vec<_>>().join(" ")
}

/// `story` with one thing less, the largest first.
fn simpler(story: &Story) -> Vec<Story> {
    let mut all = Vec::new();
    let mut with = |change: &dyn Fn(&mut Story)| {
        let mut other = story.clone();
        change(&mut other);
        if other.to_string() != story.to_string() {
            all.push(other);
        }
    };
    let acts = 0..story.acts.len();
    for index in acts.clone() {
        with(&|story| drop(story.acts.remove(index)));
    }
    with(&|story| story.early_refusals = false);
    with(&|story| story.shared = SharedHealth::Shows);
    with(&|story| story.scarce = false);
    with(&|story| story.lingers = 0);
    with(&|story| story.start_up = story.start_up.saturating_sub(1));
    for index in acts {
        with(&|story| {
            if let Act::Choose { dies, .. } = &mut story.acts[index].0 {
                *dies = None;
            }
        });
        for monitor in OUTPUTS {
            with(&|story| {
                if let Act::Choose { on, .. }
                | Act::Stop(on)
                | Act::Start(on)
                | Act::StartAndDies(on, _)
                | Act::Edit(_, on)
                | Act::Recover(on)
                | Act::Remove(on)
                | Act::Unplug(on) = &mut story.acts[index].0
                    && on.len() > 1
                {
                    on.retain(|name| *name != monitor);
                }
            });
        }
        for less in [0, 2, 1] {
            let less = |passes: usize| {
                if less == 0 {
                    0
                } else {
                    passes.saturating_sub(less)
                }
            };
            with(&|story| {
                if let Pause::Passes(passes) = &mut story.acts[index].1 {
                    *passes = less(*passes);
                }
            });
            with(&|story| {
                if let Act::Choose {
                    dies: Some((_, _, after)),
                    ..
                }
                | Act::StartAndDies(_, after) = &mut story.acts[index].0
                {
                    *after = less(*after);
                }
            });
        }
    }
    all
}

/// The same complaint from less, for whoever has to understand it. What the
/// manager says of the shortest story comes last.
fn shorten(mut story: Story) -> (Story, String) {
    let mut said = complaint(&story).expect("a story that goes wrong");
    while let Some((shorter, complaint)) = simpler(&story).into_iter().find_map(|shorter| {
        let complaint = complaint(&shorter).filter(|other| kind(other) == kind(&said))?;
        Some((shorter, complaint))
    }) {
        (story, said) = (shorter, complaint);
    }
    eprintln!("storm: the shortest story from its beginning");
    let again = complaint(&story);
    (story, again.unwrap_or(said))
}

/// Tells the stories of `seeds`; the first that go wrong are shortened.
fn tell(seeds: std::ops::Range<u64>) {
    let mut wrong = Vec::new();
    for seed in seeds {
        let story = Story::told_by(seed);
        if let Some(said) = complaint(&story) {
            eprintln!("storm seed {seed}: {said}");
            // That takes many runs of the story: a few show what is wrong.
            if wrong.len() < 2 {
                let (_, shortest) = shorten(story);
                eprintln!("in short: {shortest}");
            }
            wrong.push(seed);
        }
    }
    assert!(wrong.is_empty(), "stories that go wrong: {wrong:?}");
}

/// `acts` with nothing out of the ordinary around them.
fn story(monitors: usize, acts: Vec<(Act, Pause)>) -> Story {
    Story {
        monitors,
        start_up: 3,
        lingers: 0,
        early_refusals: false,
        shared: SharedHealth::Shows,
        scarce: false,
        shortage: Shortage::Memory,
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
#[test]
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
#[test]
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
#[test]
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
#[test]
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
#[test]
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
#[test]
fn a_change_that_was_too_late_is_answered() {
    live_through(&story(
        2,
        vec![(choose(Wallpaper::Late, &["A", "B"]), Pause::Rest)],
    ));
}

/// A change comes while the shared process of the previous one takes over: the
/// monitor leaves that process although the plan never knew it as running.
#[test]
fn a_change_during_the_handoff_of_a_shared_process_is_shown_or_refused() {
    let first = |on| choose(Wallpaper::First, on);
    let second = |on| choose(Wallpaper::Second, on);
    for passes in 6..14 {
        live_through(&story(
            2,
            vec![
                (first(&["B"]), Pause::Rest),
                (second(&["A", "B"]), Pause::Passes(passes)),
                (first(&["B"]), Pause::Rest),
            ],
        ));
    }
}

/// A choice, and a process that dies some passes into the change.
fn choose_and(
    wallpaper: Wallpaper,
    on: &[&'static str],
    victim: Victim,
    death: Death,
    after: usize,
) -> Act {
    Act::Choose {
        wallpaper,
        on: on.to_vec(),
        dies: Some((victim, death, after)),
    }
}

/// Known defect, as every one below that expects `went dark`: the manager takes
/// a picture off a monitor before another one is there.
///
/// The old process dies when the new one shows already.
#[test]
fn a_new_picture_survives_the_death_of_the_old_process() {
    let shown = Victim::Shown("B");
    let change = choose_and(Wallpaper::Second, &["B"], shown, Death::Killed, 4);
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::First, &["B"]), Pause::Rest),
            (change, Pause::Passes(3)),
        ],
    );
    told.start_up = 2;
    live_through(&told);
}

/// Both processes of a handoff are killed, the old one first: one of a monitor, and
/// one that two of them share. Nothing of them is left, and the next choice shows.
#[test]
fn a_choice_shows_after_both_processes_of_a_handoff_died() {
    for on in [&["A"][..], &["A", "B"]] {
        for after in 3..12 {
            let shown = Victim::Shown("A");
            let change = choose_and(Wallpaper::Second, on, shown, Death::Killed, after);
            let mut told = story(
                on.len(),
                vec![
                    (choose(Wallpaper::First, on), Pause::Rest),
                    (change, Pause::Passes(1)),
                    (Act::Dies(Victim::Newest, Death::Killed), Pause::Minutes(1)),
                ],
            );
            told.start_up = 2;
            live_through(&told);
        }
    }
}

/// B has its first frame when A gets the same wallpaper.
#[test]
fn a_first_frame_stays_until_a_shared_process_shows() {
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::Second, &["B"]), Pause::Passes(3)),
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(15)),
        ],
    );
    told.start_up = 2;
    live_through(&told);
}

/// The new shared process shows on B when the frame rate of C is edited.
#[test]
fn an_edit_of_a_neighbour_keeps_a_new_picture() {
    let shown = Victim::Shown("C");
    let first = choose_and(Wallpaper::Second, &["A", "C"], shown, Death::Killed, 1);
    let mut told = story(
        3,
        vec![
            (first, Pause::Passes(14)),
            (choose(Wallpaper::First, &OUTPUTS), Pause::Passes(6)),
            (Act::Edit(Edit::FrameRate, vec!["C"]), Pause::Passes(3)),
        ],
    );
    told.start_up = 4;
    live_through(&told);
}

/// The compositor was away. A and B show again, and A gets a broken wallpaper.
#[test]
fn a_broken_choice_of_a_neighbour_keeps_the_picture_after_the_compositor_was_away() {
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Rest),
            (Act::DisplayLost { silent: false }, Pause::Rest),
            (choose(Wallpaper::First, &["A", "B"]), Pause::Passes(13)),
            (choose(Wallpaper::Broken, &["A"]), Pause::Passes(15)),
        ],
    );
    told.lingers = 5;
    told.early_refusals = true;
    live_through(&told);
}

/// C shows what A gets now, and the process for both is killed.
#[test]
fn a_merge_that_dies_keeps_the_picture() {
    let merge = choose_and(
        Wallpaper::First,
        &["A", "C"],
        Victim::Newest,
        Death::Killed,
        1,
    );
    live_through(&story(
        3,
        vec![
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (merge, Pause::Passes(1)),
        ],
    ));
}

/// A and B share a process, and the one for another volume is killed.
#[test]
fn a_change_of_the_volume_that_dies_keeps_the_picture() {
    live_through(&story(
        2,
        vec![
            (choose(Wallpaper::Second, &["A", "B"]), Pause::Rest),
            (Act::Volume("B", 36), Pause::Passes(3)),
            (Act::StartAndDies(vec!["A", "B"], 0), Pause::Passes(5)),
        ],
    ));
}

/// The new process of one monitor hangs up before it shows anything.
#[test]
fn a_new_process_that_hangs_up_keeps_the_old_picture() {
    let change = choose_and(Wallpaper::First, &["C"], Victim::Newest, Death::HangsUp, 3);
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::Second, &["C"]), Pause::Rest),
            (change, Pause::Passes(10)),
        ],
    );
    told.start_up = 2;
    told.lingers = 5;
    live_through(&told);
}

/// The process for all three is never ready, and that of B dies meanwhile.
#[test]
fn a_shared_process_that_is_late_keeps_the_old_picture() {
    let merge = choose_and(
        Wallpaper::First,
        &OUTPUTS,
        Victim::Shown("B"),
        Death::RunsOut(Shortage::Device),
        2,
    );
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (merge, Pause::Minutes(1)),
        ],
    );
    told.start_up = 1;
    told.shared = SharedHealth::Late;
    live_through(&told);
}

/// Another wallpaper has its first frame on A when the person takes the old one
/// back: the old picture is there without a new frame.
#[test]
fn a_wallpaper_taken_back_is_the_one_that_shows() {
    for passes in 0..8 {
        let mut told = story(
            3,
            vec![
                (choose(Wallpaper::First, &["A", "B"]), Pause::Passes(0)),
                (choose(Wallpaper::Second, &["C"]), Pause::Rest),
                (choose(Wallpaper::Second, &["A"]), Pause::Passes(passes)),
                (choose(Wallpaper::First, &["A"]), Pause::Rest),
            ],
        );
        told.start_up = 1;
        live_through(&told);
    }
}

/// The memory holds one process. A has its first frame when the same wallpaper
/// is chosen for A and B: that B joins is no reason to darken A.
#[test]
fn a_neighbour_that_joins_without_memory_takes_no_first_frame() {
    let newest = Victim::Newest;
    let again = choose_and(Wallpaper::First, &["A"], newest, Death::LeavesOne, 2);
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::Second, &["B"]), Pause::Rest),
            (
                Act::Dies(Victim::Shown("A"), Death::HangsUp),
                Pause::Passes(7),
            ),
            (again, Pause::Passes(3)),
            (choose(Wallpaper::First, &["A", "B"]), Pause::Passes(5)),
        ],
    );
    told.start_up = 4;
    told.early_refusals = true;
    told.scarce = true;
    live_through(&told);
}

/// What changes no picture of a healthy desktop starts no process: the same
/// wallpaper again, `start`, `recover` and the frame rate.
#[test]
fn a_healthy_wallpaper_is_not_restarted() {
    for on in [&["A"][..], &["A", "B"]] {
        let acts = [
            choose(Wallpaper::First, on),
            Act::Start(on.to_vec()),
            Act::Recover(on.to_vec()),
            Act::Edit(Edit::FrameRate, on.to_vec()),
        ];
        for act in acts {
            if matches!(act, Act::Edit(..)) && on.len() == 1 {
                // Only a shared process takes another frame rate as it runs.
                continue;
            }
            let told = story(2, Vec::new());
            let what = format!("{told}{act} on {on:?} ");
            let mut person = Person::new(&told);
            person.choose(Wallpaper::First, on);
            person.pause(Pause::Rest, &what);
            let launches = person.world.launches;
            person.act(&act);
            person.pause(Pause::Minutes(1), &what);
            assert_eq!(person.world.launches, launches, "{what}starts a process");
            person.look(true, &what);
        }
    }
}

/// Every process that shows the heavy wallpaper ends of `shortage`: the
/// manager gives it up, and neither time nor an edit of the frame rate starts
/// it again. The edit is answered, and a choice does start it.
fn is_given_up_until_chosen_again(shortage: Shortage) {
    for on in [&["A"][..], &["A", "B"]] {
        let mut told = story(2, Vec::new());
        told.shortage = shortage;
        let what = format!("{told}on {on:?} ");
        let mut person = Person::new(&told);
        person.choose(Wallpaper::Heavy, on);
        person.launches_end(&what);
        person.look(true, &what);
        assert_eq!(person.given_up_on(on), on, "{what}");
        let tried = person.world.launches;
        person.act(&Act::Edit(Edit::FrameRate, on.to_vec()));
        person.pause(Pause::Minutes(2), &what);
        assert_eq!(person.world.launches, tried, "{what}nobody asked for more");
        person.answers(&what);
        person.choose(Wallpaper::Heavy, on);
        person.pause(Pause::Rest, &what);
        assert!(person.world.launches > tried, "{what}it was chosen again");
    }
}

/// An edit of its frame rate is no new try, and its end is told.
#[test]
fn a_wallpaper_that_runs_out_of_memory_is_given_up() {
    is_given_up_until_chosen_again(Shortage::Memory);
}

#[test]
fn a_wallpaper_that_runs_out_of_video_memory_is_given_up() {
    is_given_up_until_chosen_again(Shortage::VideoMemory);
}

/// An edit of its frame rate is no new try, and its end is told.
#[test]
fn a_wallpaper_that_loses_the_graphics_device_is_given_up() {
    is_given_up_until_chosen_again(Shortage::Device);
}

/// The frame rate is edited while a shared process takes over from
/// one that just died: the new one takes the edit, and its end is told.
#[test]
fn an_edit_during_a_handoff_is_answered() {
    let handoff = Act::Choose {
        wallpaper: Wallpaper::First,
        on: vec!["A", "C"],
        dies: Some((Victim::Shown("A"), Death::Quits, 11)),
    };
    let edit = Act::Edit(Edit::FrameRate, vec!["A"]);
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::Second, &["A", "B"]), Pause::Rest),
            (handoff, Pause::Passes(1)),
            (edit, Pause::Passes(12)),
        ],
    );
    told.start_up = 4;
    live_through(&told);
}

/// `start` comes while the process of the change still prepares, and that
/// process is killed at once.
#[test]
fn a_death_right_after_a_start_during_a_change_is_told() {
    for on in [&["A"][..], &["A", "B"]] {
        for shown in [false, true] {
            for (before, after) in [(0, 0), (1, 0), (4, 0), (4, 2), (6, 1)] {
                let mut acts = vec![
                    (choose(Wallpaper::First, on), Pause::Passes(before)),
                    (Act::StartAndDies(on.to_vec(), after), Pause::Rest),
                ];
                if shown {
                    acts.insert(0, (choose(Wallpaper::Second, on), Pause::Rest));
                }
                live_through(&story(2, acts));
            }
        }
    }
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

/// A monitor goes away while its own process prepares beside the shared one
/// that shows it: both would claim it when it comes back.
#[test]
fn a_monitor_that_leaves_its_neighbour_while_away_has_one_owner() {
    for passes in 0..8 {
        live_through(&story(
            2,
            vec![
                (choose(Wallpaper::First, &["A", "B"]), Pause::Rest),
                (choose(Wallpaper::Second, &["B"]), Pause::Passes(passes)),
                (Act::Unplug(vec!["B"]), Pause::Passes(3)),
                (Act::Stop(vec!["A"]), Pause::Passes(2)),
            ],
        ));
    }
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::First, &["B"]), Pause::Passes(1)),
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (choose(Wallpaper::Second, &["A", "B"]), Pause::Passes(3)),
            (
                Act::Dies(Victim::Shown("B"), Death::LeavesOne),
                Pause::Passes(1),
            ),
            (Act::Dies(Victim::Newest, Death::Quits), Pause::Passes(2)),
            (Act::Unplug(vec!["B", "C"]), Pause::Passes(1)),
            (Act::Stop(vec!["A"]), Pause::Passes(1)),
        ],
    );
    told.start_up = 0;
    live_through(&told);
}

/// A good wallpaper can always be chosen: the plan of the change before it, the
/// compositor that ended, and what a neighbour was refused are no reason not to.
#[test]
fn a_good_wallpaper_is_accepted_after_the_compositor_ended() {
    let mut told = story(3, Vec::new());
    told.start_up = 2;
    told.lingers = 5;
    let what = format!("{told}");
    let mut person = Person::new(&told);
    let newest_quits = Act::Choose {
        wallpaper: Wallpaper::Second,
        on: vec!["A", "C"],
        dies: Some((Victim::Newest, Death::Quits, 10)),
    };
    for (act, pause) in [
        (choose(Wallpaper::First, &["A"]), Pause::Passes(1)),
        (choose(Wallpaper::Second, &["B"]), Pause::Passes(1)),
        (choose(Wallpaper::First, &["C"]), Pause::Rest),
        (choose(Wallpaper::Broken, &["B", "C"]), Pause::Passes(13)),
        (choose(Wallpaper::Heavy, &["B", "C"]), Pause::Passes(6)),
        (newest_quits, Pause::Passes(5)),
        (Act::DisplayLost { silent: false }, Pause::Passes(15)),
    ] {
        person.act(&act);
        person.pause(pause, &what);
    }
    let first = person.world.good[0].clone();
    person.world.assign(&first, &["A", "C"]).unwrap();
}

/// The same without a compositor's end: a neighbour is unplugged, and the
/// others of its process get another wallpaper together with one more monitor.
#[test]
fn a_good_wallpaper_is_accepted_while_a_neighbour_is_unplugged() {
    let told = story(3, Vec::new());
    let what = format!("{told}");
    for (sharing, chosen) in [
        (&["B", "C"][..], &["A", "C"][..]),
        (&["A", "B", "C"], &["A", "C"]),
        (&["A", "B", "C"], &["C"]),
    ] {
        let mut person = Person::new(&told);
        let [first, second] = person.world.good.clone();
        person.world.assign(&first, sharing).unwrap();
        person.pause(Pause::Rest, &what);
        person.act(&Act::Unplug(vec!["B"]));
        person.pause(Pause::Passes(5), &what);
        person.world.assign(&second, chosen).unwrap();
        person.pause(Pause::Rest, &what);
        person.act(&Act::PlugAll);
        person.pause(Pause::Minutes(2), &what);
        for name in sharing {
            let wanted = if chosen.contains(name) {
                &second
            } else {
                &first
            };
            let shows = person.world.shows(name);
            assert_eq!(
                shows,
                Some(wanted.project.as_path()),
                "{sharing:?} {chosen:?} {name}"
            );
        }
    }
}

/// The shared process of A and B lost the graphics device and has just shown
/// again, and what is left of the old one still goes, when B gets another fit.
#[test]
fn an_edit_right_after_a_restart_keeps_the_picture() {
    let mut told = story(
        2,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Rest),
            (
                Act::Dies(Victim::Newest, Death::RunsOut(Shortage::Device)),
                Pause::Passes(6),
            ),
            (Act::Start(vec!["A", "B"]), Pause::Passes(3)),
            (Act::Edit(Edit::Fit, vec!["B"]), Pause::Passes(12)),
        ],
    );
    told.start_up = 1;
    told.lingers = 5;
    live_through(&told);
}

/// B and C are unplugged, A was refused another wallpaper, and the volume of
/// all three is changed.
#[test]
fn a_volume_with_neighbours_away_keeps_the_picture() {
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (Act::Unplug(vec!["B", "C"]), Pause::Passes(7)),
            (choose(Wallpaper::Late, &["A"]), Pause::Rest),
            (Act::Volume("B", 13), Pause::Rest),
        ],
    );
    told.early_refusals = true;
    live_through(&told);
}

/// A shared process shows on A. A's own next one is killed and leaves a process
/// behind, and the one after it runs out of video memory.
#[test]
fn two_failed_choices_keep_the_picture() {
    let late = choose_and(
        Wallpaper::Late,
        &["A"],
        Victim::Newest,
        Death::LeavesOne,
        13,
    );
    let broken = choose_and(
        Wallpaper::Broken,
        &["A"],
        Victim::Newest,
        Death::RunsOut(Shortage::VideoMemory),
        8,
    );
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::Second, &["C"]), Pause::Rest),
            (late, Pause::Passes(7)),
            (broken, Pause::Passes(11)),
        ],
    );
    told.start_up = 2;
    told.lingers = 5;
    live_through(&told);
}

/// B and C were refused a wallpaper while the volume of A was changed; then all
/// three get the same one.
#[test]
fn a_volume_during_a_refusal_leaves_a_wallpaper_that_can_be_chosen() {
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["C"]), Pause::Rest),
            (choose(Wallpaper::Second, &OUTPUTS), Pause::Minutes(1)),
            (Act::Edit(Edit::FrameRate, vec!["C"]), Pause::Rest),
            (Act::Recover(vec!["A", "B"]), Pause::Rest),
            (Act::Recover(vec!["B"]), Pause::Passes(10)),
            (choose(Wallpaper::Broken, &["B", "C"]), Pause::Passes(2)),
            (Act::Volume("A", 51), Pause::Passes(15)),
        ],
    );
    told.start_up = 2;
    told.early_refusals = true;
    live_through(&told);
}

/// The desktop ended twice soon after wallpapers were started, and none starts
/// by itself (decision `manager/desktop-guard`).
mod held_desktop {
    use wlr_control::protocol::ProblemCode;

    use super::*;
    use crate::manager_runtime::desktop_guard::DesktopKeeper;

    /// A session that begins with `first` on A and `second` on B, both on.
    fn session(held: bool, first: Wallpaper, second: Wallpaper) -> Person {
        let mut person = Person::new(&story(3, Vec::new()));
        let world = &mut person.world;
        let of = |wallpaper| match wallpaper {
            Wallpaper::First => world.good[0].clone(),
            _ => world.good[1].clone(),
        };
        let wanted = [on(&of(first), "A"), on(&of(second), "B")];
        let server = world.server();
        server.desktop_keeper = Some(DesktopKeeper::for_test(held));
        for assignment in wanted {
            let name = assignment.output.clone();
            server.enabled.insert(name.clone());
            server.state.outputs.entry(name.clone()).or_default();
            server.desired.insert(name, assignment);
        }
        let next = server.planned(&server.desired, &server.enabled);
        server.set_desired(&next).unwrap();
        server.persist(None, false).unwrap();
        person.pause(Pause::Rest, "the session begins");
        person
    }

    fn shows(person: &Person, name: &str) -> Option<std::path::PathBuf> {
        person.world.picture(name).map(|picture| picture.1.clone())
    }

    /// The reason `name` waits for a person.
    fn waits(person: &mut Person, name: &str) -> Option<ProblemCode> {
        let status = person.status();
        let output = status.iter().find(|output| output.name == name)?;
        let restart = output.process.as_ref()?.restart.as_ref()?;
        Some(restart.reason.as_ref()?.code.clone())
    }

    #[test]
    fn only_what_a_person_starts_is_shown() {
        for second in [Wallpaper::First, Wallpaper::Second] {
            let shared = second == Wallpaper::First;
            let mut person = session(true, Wallpaper::First, second);
            for name in ["A", "B"] {
                assert_eq!(shows(&person, name), None);
                assert_eq!(waits(&mut person, name), Some(ProblemCode::DesktopEnded));
            }
            person.act(&Act::Start(vec!["A"]));
            person.pause(Pause::Rest, "started");
            assert!(shows(&person, "A").is_some());
            // One process shows the same wallpaper on both.
            assert_eq!(shows(&person, "B").is_some(), shared);
        }
    }

    /// The person chooses another wallpaper, and it does not work: what was
    /// there before is there again, on and held, with the reason.
    #[test]
    fn a_refused_choice_brings_back_what_was_wanted() {
        for second in [Wallpaper::First, Wallpaper::Second] {
            let mut person = session(true, Wallpaper::First, second);
            let before = person.world.server().desired.clone();
            person.choose(Wallpaper::Broken, &["A"]);
            person.pause(Pause::Minutes(1), "refused");
            let server = person.world.server();
            assert_eq!(server.desired, before);
            assert!(server.enabled.contains("A"));
            assert_eq!(shows(&person, "A"), None, "nobody asked for it");
            assert_eq!(waits(&mut person, "A"), Some(ProblemCode::DesktopEnded));

            person.act(&Act::Start(vec!["A"]));
            person.pause(Pause::Rest, "started");
            assert!(shows(&person, "A").is_some());
        }
    }

    /// The minute belongs to the desktop: a monitor that is away does not hold it.
    #[test]
    fn a_monitor_that_is_away_does_not_prolong_the_trial() {
        let mut person = Person::new(&story(3, Vec::new()));
        person.world.server().desktop_keeper = Some(DesktopKeeper::for_test(false));
        person.act(&Act::Unplug(vec!["B"]));
        person.choose(Wallpaper::First, &["A"]);
        person.choose(Wallpaper::First, &["B"]);
        person.pause(Pause::Rest, "A shows");
        assert!(shows(&person, "A").is_some() && shows(&person, "B").is_none());
        let server = person.world.server();
        let now = std::time::Instant::now();
        server.observe_the_desktop(now);
        assert!(!server.desktop_keeper.as_ref().unwrap().trial_is_over());
        server.observe_the_desktop(now + std::time::Duration::from_secs(61));
        assert!(server.desktop_keeper.as_ref().unwrap().trial_is_over());
    }
}

/// The shared process refused every wallpaper, and what is left of it still goes
/// when A, which shows, and B are started.
#[test]
fn a_start_while_a_refused_process_leaves_is_answered() {
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::Second, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::Second, &["C"]), Pause::Rest),
            (Act::StartAndDies(vec!["A", "B"], 0), Pause::Passes(1)),
        ],
    );
    told.start_up = 4;
    told.lingers = 5;
    told.shared = SharedHealth::Refuses;
    live_through(&told);
}

/// A process that answers at once refuses its wallpaper in the same pass.
#[test]
fn a_wallpaper_refused_at_once_goes_back_to_the_one_before() {
    let mut told = story(
        3,
        vec![
            (choose(Wallpaper::First, &["A"]), Pause::Passes(0)),
            (choose(Wallpaper::First, &["B"]), Pause::Passes(0)),
            (choose(Wallpaper::Second, &["C"]), Pause::Rest),
            (choose(Wallpaper::Broken, &["C"]), Pause::Passes(0)),
        ],
    );
    told.start_up = 0;
    told.shortage = Shortage::Device;
    live_through(&told);
}
