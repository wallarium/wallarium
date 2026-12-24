//! Where a choice for certain monitors is written.

use crate::{
    edit::Change,
    machine::Machine,
    monitor::{Monitor, Source},
    names::{MonitorName, OneMonitor, Shown, WallpaperName},
    settings::{MonitorSetting, Settings},
    value::Property,
};

/// One value for certain monitors.
///
/// A choice that is only shown, or not saved yet, is the same edit made in a
/// copy of the text. So what is shown cannot differ from what the file will
/// say, and there is one rule for the place. The place is not kept: until the
/// choice is written, the file and the monitors may change.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    outputs: Vec<OneMonitor>,
    /// What was chosen.
    pub value: Chosen,
}

/// What was chosen; no value means the default.
#[derive(Debug, Clone, PartialEq)]
pub enum Chosen {
    /// A key of the monitors.
    Monitor(MonitorSetting),
    /// A property of a wallpaper.
    Property {
        /// The wallpaper.
        wallpaper: WallpaperName,
        /// The property.
        name: String,
        /// Its value.
        value: Option<Property>,
    },
}

impl Choice {
    /// `value` for the monitors on these connectors; `None` without any.
    pub fn new(outputs: Vec<OneMonitor>, value: Chosen) -> Option<Self> {
        (!outputs.is_empty()).then_some(Self { outputs, value })
    }

    /// The connectors.
    pub fn outputs(&self) -> &[OneMonitor] {
        &self.outputs
    }

    /// The part for those of its monitors that `keep` names; `None`: none.
    ///
    /// Parts written one after another act like the whole, but on these monitors
    /// only: each goes into a section of its own and `any` stays old. When the
    /// last monitor is ready, write the whole choice.
    pub fn only(&self, keep: impl Fn(&str) -> bool) -> Option<Self> {
        let mut outputs = self.outputs.clone();
        outputs.retain(|output| keep(output.as_str()));
        Self::new(outputs, self.value.clone())
    }

    /// The edits that make the choice act. A monitor the machine does not know
    /// is left out.
    pub fn placed(&self, settings: &Settings, machine: &Machine<'_>) -> Vec<Change> {
        match &self.value {
            Chosen::Monitor(setting) => {
                let place = Place {
                    chosen: &self.outputs,
                    machine,
                    shares: &|_| true,
                    own: &|monitor| {
                        settings
                            .sections_of(monitor)
                            .into_iter()
                            .filter(|(source, ..)| *source != Source::Any)
                            .map(|(source, name, section)| Own {
                                source,
                                name: name.clone(),
                                has_value: section.has(setting),
                            })
                            .collect()
                    },
                };
                place
                    .find()
                    .into_iter()
                    .map(|(name, act)| {
                        let setting = match act {
                            Act::Set => setting.clone(),
                            Act::Clear => setting.cleared(),
                        };
                        Change::Monitor(name, setting)
                    })
                    .collect()
            }
            Chosen::Property {
                wallpaper,
                name,
                value,
            } => {
                let section = machine.section_name(settings, wallpaper);
                let place = Place {
                    chosen: &self.outputs,
                    machine,
                    shares: &|monitor| match settings.monitor(monitor).wallpaper.value {
                        Shown::Nothing => false,
                        Shown::Wallpaper(shown) => machine.same_wallpaper(&shown, wallpaper),
                    },
                    own: &|monitor| {
                        let on = settings.wallpapers.get(&section).map(|section| &section.on);
                        let mut own: Vec<_> = on
                            .into_iter()
                            .flatten()
                            .filter_map(|(on, properties)| {
                                Some(Own {
                                    source: monitor.own_source(on)?,
                                    name: MonitorName::Named(on.clone()),
                                    has_value: properties.contains_key(name),
                                })
                            })
                            .collect();
                        own.sort_by_key(|own| own.source);
                        own
                    },
                };
                place
                    .find()
                    .into_iter()
                    .map(|(on, act)| Change::Property {
                        wallpaper: section.clone(),
                        on: match on {
                            MonitorName::Any => None,
                            MonitorName::Named(on) => Some(on),
                        },
                        name: name.clone(),
                        value: match act {
                            Act::Set => value.clone(),
                            Act::Clear => None,
                        },
                    })
                    .collect()
            }
        }
    }
}

/// A section that acts on one monitor or on those of one model.
struct Own {
    source: Source,
    name: MonitorName,
    /// Whether the chosen key has a value there.
    has_value: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Set,
    Clear,
}

/// The rule for the place. The common section is `any`, or the wallpaper's own
/// properties; `shares` tells which monitors that section is about.
struct Place<'a> {
    chosen: &'a [OneMonitor],
    machine: &'a Machine<'a>,
    shares: &'a dyn Fn(&Monitor) -> bool,
    /// Its own sections, the strongest first.
    own: &'a dyn Fn(&Monitor) -> Vec<Own>,
}

impl Place<'_> {
    /// The sections to change. The first rule that fits:
    /// 1. several monitors were chosen and they are exactly the connected ones:
    ///    the common section, and their own values go;
    /// 2. the monitor has a value of its own: the same section;
    /// 3. the common section is about no other known monitor, and nothing
    ///    stronger has a value: the common section;
    /// 4. the monitor's section, an existing one or a new one.
    ///
    /// Reading is wider than writing: a section named by a model acts on every
    /// monitor of that model, so the program writes there only if all of them
    /// were chosen, and otherwise into the connector's section.
    fn find(&self) -> Vec<(MonitorName, Act)> {
        let is_chosen = |monitor: &Monitor| {
            self.chosen
                .iter()
                .any(|chosen| chosen.as_str() == monitor.connector())
        };
        let known = self.machine.known;
        let chosen: Vec<&Monitor> = known.iter().filter(|one| is_chosen(one)).collect();
        let connected: Vec<&Monitor> = self
            .machine
            .connected
            .iter()
            .filter(|one| (self.shares)(one))
            .collect();
        let is_connected =
            |one: &&Monitor| connected.iter().any(|c| c.connector() == one.connector());

        let mut places: Vec<(MonitorName, Act)> = Vec::new();
        let mut add = |name: MonitorName, act: Act| {
            if !places.contains(&(name.clone(), act)) {
                places.push((name, act));
            }
        };
        let everywhere = chosen.len() > 1
            && connected.iter().all(|one| is_chosen(one))
            && chosen.iter().all(is_connected);
        if everywhere {
            for monitor in chosen {
                for own in (self.own)(monitor) {
                    if own.has_value {
                        add(own.name, Act::Clear);
                    }
                }
            }
            add(MonitorName::Any, Act::Set);
            return places;
        }
        for monitor in chosen {
            let mut own = (self.own)(monitor);
            let differs = own.iter().any(|own| own.has_value);
            own.retain(|own| {
                own.source == Source::Connector || monitor.same_model(known).all(is_chosen)
            });
            let alone = known
                .iter()
                .filter(|one| (self.shares)(one))
                .all(|one| one.connector() == monitor.connector());
            let with_value = own.iter().position(|own| own.has_value);
            let name = if let Some(index) = with_value {
                own.swap_remove(index).name
            } else if alone && !differs {
                MonitorName::Any
            } else if !own.is_empty() {
                own.swap_remove(0).name
            } else {
                monitor.section_name(known)
            };
            add(name, Act::Set);
        }
        places
    }
}
