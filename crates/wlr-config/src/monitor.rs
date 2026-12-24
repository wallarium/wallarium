//! Which values act on a monitor, and where a choice for it is written.

use std::collections::BTreeMap;

use wlr_control::protocol::{Assignment, Fit, OutputPower, Position};

use crate::{
    edit::Change,
    names::{MonitorName, OneMonitor, Shown, WallpaperName},
    settings::{MonitorSection, MonitorSetting, Settings},
    value::{Fps, Property, Rule},
};

/// A monitor of this machine, as the file can name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    connector: OneMonitor,
    model: Option<OneMonitor>,
}

impl Monitor {
    /// The monitor on `connector` with the model string its compositor reports.
    ///
    /// The model is the product name from the EDID. Compositors pass it on in
    /// slightly different forms, and the file has to mean the same under each:
    /// niri keeps the padding spaces, KWin puts the connector in front
    /// (`eDP-1-ATNA40HQ05-0`) when the monitor has no serial number. A code
    /// (`0x4242`), `unknown` and the bare connector stand for a missing name.
    /// The manufacturer is no part of the name: GNOME reports a three-letter
    /// code (`DEL`) where the others report a company (`Dell Inc.`).
    pub fn new(connector: OneMonitor, reported_model: Option<&str>) -> Self {
        let model = reported_model
            .map(str::trim)
            .filter(|model| *model != connector.as_str())
            .map(|model| {
                model
                    .strip_prefix(connector.as_str())
                    .and_then(|rest| rest.strip_prefix('-'))
                    .unwrap_or(model)
                    .trim()
            })
            .filter(|model| !model.eq_ignore_ascii_case("unknown") && !model.starts_with("0x"))
            .and_then(OneMonitor::parse);
        Self { connector, model }
    }

    /// Connector (`DP-1`).
    pub fn connector(&self) -> &str {
        self.connector.as_str()
    }

    /// Model, if the monitor has a usable one.
    pub fn model(&self) -> Option<&str> {
        self.model.as_ref().map(OneMonitor::as_str)
    }

    /// How strongly a section called `name` acts on this monitor; `None`: not at all.
    fn source(&self, name: &MonitorName) -> Option<Source> {
        match name {
            MonitorName::Any => Some(Source::Any),
            MonitorName::Named(name) => self.own_source(name),
        }
    }

    fn own_source(&self, name: &OneMonitor) -> Option<Source> {
        if *name == self.connector {
            Some(Source::Connector)
        } else {
            (Some(name) == self.model.as_ref()).then_some(Source::Model)
        }
    }

    /// The name of a new section for this monitor: its model when it is the
    /// only one of that model among `known`, otherwise its connector.
    pub fn section_name(&self, known: &[Self]) -> MonitorName {
        let model = self
            .model
            .as_ref()
            .filter(|_| self.same_model(known).next().is_none());
        MonitorName::Named(model.unwrap_or(&self.connector).clone())
    }

    /// Other monitors of `among` with the same model.
    fn same_model<'a>(&'a self, among: &'a [Self]) -> impl Iterator<Item = &'a Self> {
        among.iter().filter(|other| {
            other.connector != self.connector && self.model.is_some() && other.model == self.model
        })
    }
}

/// The exact name to suggest for a section that matched none of the
/// `connected` monitors.
///
/// People coming from niri or sway write `Dell Inc. DELL U2720Q 1234`. That is
/// not a second name; the hint is given when the section, ignoring letter
/// case, is or contains the model of a connected monitor. `None` also for a
/// section that does act on a connected monitor. A section without a monitor
/// is no problem in itself: one file serves several machines.
pub fn unmatched_hint<'a>(section: &MonitorName, connected: &'a [Monitor]) -> Option<&'a str> {
    if connected
        .iter()
        .any(|monitor| monitor.source(section).is_some())
    {
        return None;
    }
    let written = section.as_str().to_lowercase();
    connected
        .iter()
        .filter_map(Monitor::model)
        .filter(|model| written.contains(&model.to_lowercase()))
        .max_by_key(|model| model.len())
}

/// Where a value comes from, the strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// The section of the connector.
    Connector,
    /// The section of the model.
    Model,
    /// The section every monitor shares: `any`, or the wallpaper's own properties.
    Any,
    /// Nothing in the file.
    Default,
}

/// A value and where it comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective<T> {
    /// The value.
    pub value: T,
    /// Its section.
    pub source: Source,
}

/// Everything that acts on one monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveMonitor {
    /// What to show.
    pub wallpaper: Effective<Shown>,
    /// Frame rate.
    pub fps: Effective<Fps>,
    /// While windows cover the wallpaper.
    pub when_covered: Effective<Rule>,
    /// While a fullscreen window covers it.
    pub when_fullscreen: Effective<Rule>,
    /// How the picture fills the screen.
    pub fit: Effective<Fit>,
    /// Which part of a cropped picture stays visible.
    pub position: Effective<Position>,
}

impl Settings {
    /// The values acting on `monitor`: each key on its own, the connector over
    /// the model over `any` over the default.
    pub fn monitor(&self, monitor: &Monitor) -> EffectiveMonitor {
        let sections = self.sections_of(monitor);
        EffectiveMonitor {
            wallpaper: strongest(&sections, |section| &section.wallpaper, Shown::Nothing),
            fps: strongest(
                &sections,
                |section| &section.fps,
                Fps::cap(Assignment::DEFAULT_FPS).expect("the default is within the range"),
            ),
            when_covered: strongest(
                &sections,
                |section| &section.when_covered,
                Rule::new(OutputPower::DEFAULT_OCCLUDED).expect("the default is a valid policy"),
            ),
            when_fullscreen: strongest(
                &sections,
                |section| &section.when_fullscreen,
                Rule::new(OutputPower::DEFAULT_FULLSCREEN).expect("the default is a valid policy"),
            ),
            fit: strongest(&sections, |section| &section.fit, Fit::default()),
            position: strongest(&sections, |section| &section.position, Position::CENTER),
        }
    }

    /// The property values `wallpaper` gets on `monitor`: its own ones under
    /// the differences of the model and of the connector.
    pub fn properties(
        &self,
        wallpaper: &WallpaperName,
        monitor: &Monitor,
    ) -> BTreeMap<&str, Effective<&Property>> {
        let mut effective = BTreeMap::new();
        let Some(wallpaper) = self.wallpapers.get(wallpaper) else {
            return effective;
        };
        let mut layers = vec![(Source::Any, &wallpaper.properties)];
        layers.extend(
            wallpaper
                .on
                .iter()
                .filter_map(|(name, own)| Some((monitor.own_source(name)?, own))),
        );
        layers.sort_by_key(|(source, _)| std::cmp::Reverse(*source));
        for (source, properties) in layers {
            for (name, value) in properties {
                effective.insert(name.as_str(), Effective { value, source });
            }
        }
        effective
    }

    /// Sections acting on `monitor`, the strongest first.
    fn sections_of(&self, monitor: &Monitor) -> Vec<(Source, &MonitorName, &MonitorSection)> {
        let mut sections: Vec<_> = self
            .monitors
            .iter()
            .filter_map(|(name, section)| Some((monitor.source(name)?, name, section)))
            .collect();
        sections.sort_by_key(|(source, ..)| *source);
        sections
    }
}

fn strongest<T: Clone>(
    sections: &[(Source, &MonitorName, &MonitorSection)],
    key: impl Fn(&MonitorSection) -> &Option<T>,
    default: T,
) -> Effective<T> {
    sections
        .iter()
        .find_map(|(source, _, section)| {
            key(section).clone().map(|value| Effective {
                value,
                source: *source,
            })
        })
        .unwrap_or(Effective {
            value: default,
            source: Source::Default,
        })
}

/// The edits that make `setting` act on the `chosen` monitors.
///
/// `connected` are the monitors plugged in now, `known` every monitor this
/// machine has seen, the connected ones included. The first rule that fits:
/// 1. several monitors were chosen and they are exactly the connected ones:
///    `any`, and their own values go;
/// 2. the monitor has a value of its own: the same section;
/// 3. the machine knows only this monitor: `any`;
/// 4. the monitor's section, an existing one or a new one.
///
/// Reading is wider than writing: a section named by a model acts on every
/// monitor of that model, so the program writes there only if all of them
/// were chosen, and otherwise into the connector's section.
pub fn place_choice(
    settings: &Settings,
    setting: &MonitorSetting,
    chosen: &[Monitor],
    connected: &[Monitor],
    known: &[Monitor],
) -> Vec<Change> {
    let is_chosen = |monitor: &Monitor| {
        chosen
            .iter()
            .any(|chosen| chosen.connector == monitor.connector)
    };
    let own_sections = |monitor: &Monitor| {
        let mut sections = settings.sections_of(monitor);
        sections.retain(|(source, ..)| *source != Source::Any);
        sections
    };

    let mut changes: Vec<Change> = Vec::new();
    let mut add = |name: &MonitorName, setting: MonitorSetting| {
        let change = Change::Monitor(name.clone(), setting);
        if !changes.contains(&change) {
            changes.push(change);
        }
    };

    let is_connected = |monitor: &Monitor| {
        connected
            .iter()
            .any(|connected| connected.connector == monitor.connector)
    };
    if chosen.len() > 1 && connected.iter().all(is_chosen) && chosen.iter().all(is_connected) {
        for monitor in chosen {
            for (_, name, section) in own_sections(monitor) {
                if section.has(setting) {
                    add(name, setting.cleared());
                }
            }
        }
        add(&MonitorName::Any, setting.clone());
        return changes;
    }

    for monitor in chosen {
        let mut own = own_sections(monitor);
        own.retain(|(source, ..)| {
            *source == Source::Connector || monitor.same_model(known).all(is_chosen)
        });
        let with_value = own.iter().find(|(_, _, section)| section.has(setting));
        let alone = known
            .iter()
            .all(|known| known.connector == monitor.connector);
        if let Some((_, name, _)) = with_value {
            add(name, setting.clone());
        } else if alone {
            add(&MonitorName::Any, setting.clone());
        } else if let Some((_, name, _)) = own.first() {
            add(name, setting.clone());
        } else {
            add(&monitor.section_name(known), setting.clone());
        }
    }
    changes
}
