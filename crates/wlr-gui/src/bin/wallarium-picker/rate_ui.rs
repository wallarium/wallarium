//! «Speed of effects» card on the monitors page (`ui/playback.slint`).
//!
//! The card and its knob row share the offer of all checked wallpapers.
//! Gestures and immediate requests are handled in [`super::knobs_ui`].

use slint::{ComponentHandle, ModelRc, VecModel};
use wlr_gui::playback::{self, Offer};

use super::App;
use crate::RateBackend;

impl App {
    fn rate_backend<R>(&self, f: impl FnOnce(&RateBackend<'_>) -> R) -> Option<R> {
        self.window()
            .map(|window| f(&window.global::<RateBackend>()))
    }

    /// Asks the engine about the checked wallpapers so their capabilities
    /// determine which settings the panel offers.
    pub(super) fn inspect_monitor_wallpapers(&mut self) {
        if !self.online {
            return;
        }
        let mut jobs = Vec::new();
        let projects = self
            .views
            .iter()
            .filter(|view| self.targets.contains(&view.name))
            .filter_map(|view| view.desired().map(|assignment| &assignment.project));
        for project in projects {
            if self.inspected.contains_key(project) || self.monitor_inspects.contains(project) {
                continue;
            }
            if let Some(entry) = self.entries.iter().find(|entry| &entry.dir == project) {
                jobs.push(self.inspect_job(entry));
                self.monitor_inspects.insert(project.clone());
            }
        }
        if !jobs.is_empty()
            && let Some(link) = &self.link
        {
            link.inspect_later(jobs);
        }
    }

    /// Shared playback capability of all checked wallpapers.
    pub(super) fn checked_rate_offer(&self) -> Offer {
        Offer::combine(
            self.views
                .iter()
                .filter(|view| self.targets.contains(&view.name))
                .filter_map(|view| view.desired())
                .map(|assignment| {
                    self.inspected
                        .get(&assignment.project)
                        .map(|inspect| &inspect.capabilities.playback_rate)
                }),
        )
    }

    /// Fills the card with the shared offer and the lead monitor's status.
    pub(super) fn refresh_rate_card(&mut self) {
        let offer = self.checked_rate_offer();
        let applied = self
            .current_view()
            .and_then(|view| playback::applied(self.status.as_ref(), &view.name))
            .map_or(0.0, rate);
        let presets: Vec<f32> = offer
            .range()
            .into_iter()
            .flat_map(|range| range.presets())
            .map(rate)
            .collect();
        self.rate_backend(|r| {
            r.set_mode(offer.code());
            r.set_reason(offer.reason().into());
            r.set_applied(applied);
            r.set_presets(ModelRc::new(VecModel::from(presets)));
        });
    }
}

/// Hundredths as a slider rate.
fn rate(hundredths: u16) -> f32 {
    f32::from(hundredths) / 100.0
}
