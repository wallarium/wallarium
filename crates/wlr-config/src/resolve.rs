//! What the settings mean for each monitor of a machine.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use wlr_control::protocol::{
    Assignment, DesktopMode, Fit, FpsMode, IdlePolicy, ManagerAudio, ManagerPower, ManagerSettings,
    OutputPower, ProjectKind, RecentWallpapers, RejectionCode, WallpaperAudio, WebSettings,
};

use crate::{
    machine::{Absent, Library, Machine, Project, is_sound},
    monitor::{EffectiveMonitor, Monitor, Source, unmatched_hint},
    names::{Shown, WallpaperName},
    read::dotted,
    settings::{ON, PROPERTIES, Settings, Wallpaper, WallpaperSection, WallpaperSetting},
    value::Rule,
};

/// Everything the settings ask for on one machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// By connector, for every known monitor.
    pub monitors: BTreeMap<String, Planned>,
    /// Sound of the wallpapers above, by the directory it belongs to.
    pub sound: BTreeMap<PathBuf, Sound>,
    /// Settings of the service.
    pub manager: ManagerSettings,
    /// Whether the power rules act at all.
    pub automatic: DesktopMode,
    /// What has no effect here, and why. Nothing else is held up by it.
    pub remarks: Vec<Remark>,
}

/// Sound of a wallpaper.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    /// The wallpaper as the file names it.
    pub wallpaper: WallpaperName,
    /// How it sounds.
    pub audio: WallpaperAudio,
}

/// What a monitor is to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Planned {
    /// No wallpaper.
    Nothing,
    /// This one.
    Show {
        /// Its name.
        wallpaper: WallpaperName,
        /// How to show it.
        assignment: Box<Assignment>,
    },
    /// One that cannot be shown here.
    Absent {
        /// Its name.
        wallpaper: WallpaperName,
        /// Why not.
        why: Absent,
    },
}

/// A line of the file that does not do what it seems to on this machine. A
/// value is never a part of it: it may be private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remark {
    /// Full name of the key or section.
    pub key: String,
    /// What is wrong.
    pub kind: RemarkKind,
}

/// What a [`Remark`] is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemarkKind {
    /// Sound of a preset is that of the wallpaper it changes.
    SoundOfBase {
        /// The section to write it in.
        section: String,
    },
    /// The wallpaper does not take this property.
    Property(RejectionCode),
    /// The key does nothing for wallpapers of this kind.
    NoEffect(ProjectKind),
    /// Another section is about the same wallpaper, and that one acts.
    SameWallpaper {
        /// The one that acts.
        section: String,
    },
    /// The section matches no monitor, but nearly names one.
    MonitorName {
        /// The model to write.
        model: String,
    },
}

/// What `settings` ask for on `machine`.
///
/// A value for a wallpaper it does not suit is left out with a remark; the
/// wallpaper is shown without it.
pub fn resolve(settings: &Settings, machine: &Machine<'_>) -> Resolved {
    let mut resolver = Resolver {
        settings,
        machine,
        sound: BTreeMap::new(),
        remarks: Vec::new(),
    };
    let monitors = machine
        .known
        .iter()
        .map(|monitor| (monitor.connector().to_owned(), resolver.monitor(monitor)))
        .collect();
    for section in settings.monitors.keys() {
        if let Some(model) = unmatched_hint(section, machine.connected) {
            resolver.remark(
                &["monitor", section.as_str()],
                RemarkKind::MonitorName {
                    model: model.to_owned(),
                },
            );
        }
    }
    Resolved {
        monitors,
        sound: resolver.sound,
        manager: manager_settings(settings),
        automatic: match settings.power.automatic {
            Some(false) => DesktopMode::Off,
            _ => DesktopMode::Auto,
        },
        remarks: resolver.remarks,
    }
}

struct Resolver<'a> {
    settings: &'a Settings,
    machine: &'a Machine<'a>,
    sound: BTreeMap<PathBuf, Sound>,
    remarks: Vec<Remark>,
}

impl Planned {
    /// The wallpaper the file names, whether it is here or not.
    pub fn wallpaper(&self) -> Option<&WallpaperName> {
        match self {
            Self::Nothing => None,
            Self::Show { wallpaper, .. } | Self::Absent { wallpaper, .. } => Some(wallpaper),
        }
    }
}

impl<'a> Resolver<'a> {
    fn monitor(&mut self, monitor: &Monitor) -> Planned {
        let effective = self.settings.monitor(monitor);
        let Shown::Wallpaper(wallpaper) = effective.wallpaper.value.clone() else {
            return Planned::Nothing;
        };
        let library: &dyn Library = self.machine.library;
        let found = library
            .find(&wallpaper)
            .ok_or(Absent::NotFound)
            .and_then(|directory| Ok((library.project(&directory)?, directory)));
        match found {
            Ok((project, directory)) => {
                let assignment =
                    self.assignment(monitor, &effective, &wallpaper, &project, directory);
                Planned::Show {
                    wallpaper,
                    assignment: Box::new(assignment),
                }
            }
            Err(why) => Planned::Absent { wallpaper, why },
        }
    }

    fn assignment(
        &mut self,
        monitor: &Monitor,
        effective: &EffectiveMonitor,
        wallpaper: &WallpaperName,
        project: &Project,
        directory: PathBuf,
    ) -> Assignment {
        let mut assignment = Assignment::new(monitor.connector(), &directory);
        // A preset is told as laid over the wallpaper it changes, the last one of
        // its chain: clients find the sound by `project`.
        if let Some(base) = &project.base {
            assignment.project.clone_from(&base.directory);
            assignment.preset = Some(directory.clone());
        }
        let fps = effective.fps.value;
        assignment.fps = fps.as_cap();
        if let Some(divisor) = fps.as_divisor() {
            assignment.fps_mode = FpsMode::RefreshDivisor;
            assignment.divisor = Some(u8::try_from(divisor.get()).expect("a small divisor"));
        }
        assignment.power = Some(OutputPower {
            occluded: Some(effective.when_covered.value.policy().clone()),
            fullscreen: Some(effective.when_fullscreen.value.policy().clone()),
        });
        // `any` serves pictures and pages alike: no remark.
        if project.kind != ProjectKind::Web {
            assignment.fit = effective.fit.value.clone();
            if assignment.fit == Fit::Cover {
                assignment.position = effective.position.value;
            }
        }
        assignment.dependencies.clone_from(&project.dependencies);
        assignment.assets.clone_from(&project.assets);

        if let Some((name, section)) = self.section(wallpaper) {
            let written = name.to_string();
            for setting in section.common.given() {
                let path = ["wallpaper", &written, setting.key()];
                match &project.base {
                    Some(base) if is_sound(&setting) => {
                        let base = self.machine.section_name(self.settings, &base.name);
                        let section = dotted(&["wallpaper", &base.to_string()]);
                        self.remark(&path, RemarkKind::SoundOfBase { section });
                    }
                    _ if !project.heeds(&setting) => {
                        self.remark(&path, RemarkKind::NoEffect(project.kind));
                    }
                    _ => apply(setting, &mut assignment),
                }
            }
            self.properties(monitor, name, &directory, &mut assignment);
        }
        // Whether a page has options or not is one thing to the service only
        // if they are always there.
        if project.kind == ProjectKind::Web {
            assignment.web.get_or_insert_with(WebSettings::default);
        }

        let (owner, owner_directory) = match &project.base {
            Some(base) => (&base.name, base.directory.clone()),
            None => (wallpaper, directory),
        };
        if !self.sound.contains_key(&owner_directory) {
            let audio = self
                .section(owner)
                .map(|(_, section)| sound(&section.common))
                .unwrap_or_default();
            let wallpaper = owner.clone();
            self.sound
                .insert(owner_directory, Sound { wallpaper, audio });
        }
        assignment.canonical()
    }

    fn properties(
        &mut self,
        monitor: &Monitor,
        wallpaper: &WallpaperName,
        directory: &Path,
        assignment: &mut Assignment,
    ) {
        let written = wallpaper.to_string();
        for (property, effective) in self.settings.properties(wallpaper, monitor) {
            let library = self.machine.library;
            match library.property(directory, property, effective.value) {
                Ok(value) => {
                    assignment.properties.insert(property.to_owned(), value);
                }
                Err(code) => {
                    let on = match effective.source {
                        Source::Connector => Some(monitor.connector()),
                        Source::Model => monitor.model(),
                        Source::Any | Source::Default => None,
                    };
                    let mut path = vec!["wallpaper", &written];
                    path.extend(on.into_iter().flat_map(|on| [ON, on]));
                    path.extend([PROPERTIES, property]);
                    self.remark(&path, RemarkKind::Property(code));
                }
            }
        }
    }

    /// The acting section about a wallpaper; the others get a remark.
    fn section(&mut self, wallpaper: &WallpaperName) -> Option<(&'a WallpaperName, &'a Wallpaper)> {
        let sections = self.machine.sections(self.settings, wallpaper);
        let (&(acting, section), others) = sections.split_first()?;
        for (other, _) in others {
            self.remark(
                &["wallpaper", &other.to_string()],
                RemarkKind::SameWallpaper {
                    section: dotted(&["wallpaper", &acting.to_string()]),
                },
            );
        }
        Some((acting, section))
    }

    fn remark(&mut self, path: &[&str], kind: RemarkKind) {
        let remark = Remark {
            key: dotted(path),
            kind,
        };
        if !self.remarks.contains(&remark) {
            self.remarks.push(remark);
        }
    }
}

/// Puts a key of `[wallpaper.…]` that is not about sound into `assignment`.
fn apply(setting: WallpaperSetting, assignment: &mut Assignment) {
    match setting {
        WallpaperSetting::Speed(speed) => assignment.playback_rate = speed,
        WallpaperSetting::Mouse(mouse) => assignment.pointer = mouse,
        WallpaperSetting::Timezone(zone) => {
            assignment.web.get_or_insert_default().timezone =
                zone.map(|zone| zone.as_str().to_owned());
        }
        WallpaperSetting::Renderer(renderer) => {
            assignment.web.get_or_insert_default().renderer_policy = renderer;
        }
        WallpaperSetting::VideoColor(color) => {
            assignment.video_color = color.unwrap_or_default();
        }
        WallpaperSetting::FramePacing(pacing) => assignment.presentation_mode = pacing,
        WallpaperSetting::Volume(_)
        | WallpaperSetting::Muted(_)
        | WallpaperSetting::Speaker(_)
        | WallpaperSetting::ReactToSound(_)
        | WallpaperSetting::ListenTo(_) => {}
    }
}

fn sound(section: &WallpaperSection) -> WallpaperAudio {
    let device = |name: &Option<crate::Name>| name.as_ref().map(|name| name.as_str().to_owned());
    WallpaperAudio {
        volume: section
            .volume
            .map(|volume| u8::try_from(volume.get()).expect("at most 100")),
        mute: section.muted,
        sink: device(&section.speaker),
        analysis: section.react_to_sound,
        source: device(&section.listen_to),
    }
    .canonical()
}

fn manager_settings(settings: &Settings) -> ManagerSettings {
    let policy = |rule: &Option<Rule>| rule.as_ref().map(|rule| rule.policy().clone());
    let power = &settings.power;
    let idle = (power.when_idle.is_some() || power.idle_after.is_some()).then(|| {
        let default = ManagerPower::DEFAULT_IDLE;
        let rule = policy(&power.when_idle).unwrap_or_else(|| default.policy());
        IdlePolicy {
            mode: rule.mode,
            fps: rule.fps,
            after_s: power
                .idle_after
                .map(|after| after.get())
                .or(default.after_s),
        }
    });
    let power = ManagerPower {
        idle,
        locked: policy(&power.when_locked),
        battery: policy(&power.on_battery),
    };
    let recent = RecentWallpapers {
        keep: settings.performance.keep_recent.map(|keep| keep.get()),
        for_s: settings.performance.keep_recent_for.map(|time| time.get()),
    };
    let audio = ManagerAudio {
        automute: settings.sound.mute_when_other_apps_play,
    };
    ManagerSettings {
        power: (power != ManagerPower::default()).then_some(power),
        shared_processes: settings.performance.share_identical,
        pointer: settings.input.mouse,
        audio: (audio != ManagerAudio::default()).then_some(audio),
        recent: (recent != RecentWallpapers::default()).then_some(recent),
    }
}
