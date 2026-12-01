//! «Speed of effects» card on the monitors page (`ui/playback.slint`).
//!
//! The card and its knob row share the offer of all checked wallpapers.
//! Gestures and immediate requests are handled in [`super::knobs_ui`].

use std::path::Path;

use slint::{ComponentHandle, ModelRc, VecModel};
use wlr_control::protocol::Request;
use wlr_gui::{
    assign::{self, ApplyChoice},
    playback::{self, Choices, Key, Offer},
};

use super::App;
use crate::RateBackend;

/// State of the card kept by the controller.
#[derive(Default)]
pub struct RateUi {
    /// What the user chose per monitor.
    choices: Choices,
}

impl App {
    fn rate_backend<R>(&self, f: impl FnOnce(&RateBackend<'_>) -> R) -> Option<R> {
        self.window()
            .map(|window| f(&window.global::<RateBackend>()))
    }

    /// What the card offers for `project`, from the engine's `inspect`.
    fn rate_offer_of(&self, project: &Path) -> Offer {
        Offer::combine([self
            .selected_inspection(project)
            .or_else(|| self.inspected.get(project))
            .map(|inspect| &inspect.capabilities.playback_rate)])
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
        if let Some(status) = &self.status {
            let inspected = &self.inspected;
            self.rate.choices.learn(status, |project| {
                Offer::combine([inspected
                    .get(project)
                    .map(|inspect| &inspect.capabilities.playback_rate)])
            });
        }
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
        self.refresh_clamp_note();
    }

    /// Remembers the rate sent to each touched monitor and clears its old hold.
    pub(super) fn record_rate_choice(&mut self, request: &Request) {
        for assignment in assign::assignments_of(request) {
            self.rate
                .choices
                .choose(Key::of(&assignment.output), playback::rate_of(assignment));
        }
        self.refresh_clamp_note();
    }

    fn refresh_clamp_note(&self) {
        let held = self
            .current_view()
            .and_then(|view| self.rate.choices.held(&Key::of(&view.name)));
        let (from, to) = held.map_or((0.0, 0.0), |(wanted, got)| (rate(wanted), rate(got)));
        self.rate_backend(|r| {
            r.set_clamped_from(from);
            r.set_clamped_to(to);
        });
    }

    /// A wallpaper change: no rate for a wallpaper without speed control,
    /// the remembered one back (held to the new range) for one with it.
    pub(super) fn fit_rate(&mut self, request: &mut Request, choice: &ApplyChoice) {
        let shown = choice.preset.as_ref().unwrap_or(&choice.project);
        let offer = self.rate_offer_of(shown);
        let fitted = playback::fit_request(request, &self.rate.choices, &offer);
        self.rate.choices.note(&fitted);
    }
}

/// Hundredths as a slider rate.
fn rate(hundredths: u16) -> f32 {
    f32::from(hundredths) / 100.0
}
