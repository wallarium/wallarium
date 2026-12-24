//! The setup wizard and the library states in the window (`ui/onboarding.slint`).
//!
//! A child of the controller module: it works on [`App`]'s state like the
//! rest of `app.rs`, kept apart to keep that file navigable. The logic
//! (states, steps, recommendations, the «Set» request) is in
//! [`wlr_gui::onboarding`] and tested there.

use std::path::{Path, PathBuf};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use wlr_gui::{
    assign,
    catalog::library,
    errors,
    link::InspectJob,
    onboarding::{self, ApplyBlock, LibraryState, Step, Transition, Wizard},
};
use wlr_host_env::steam;

use super::{App, Pending, expand_home, with_app};
use crate::{AppWindow, Onboarding, PickData, view};

/// Wires the wizard's callbacks.
pub fn wire(window: &AppWindow) {
    let o = window.global::<Onboarding>();
    o.on_next(|| with_app(|app| app.wizard_step(Wizard::advance)));
    o.on_back(|| with_app(|app| app.wizard_step(Wizard::back)));
    o.on_go(|index| {
        with_app(move |app| {
            if let Some(step) = Step::from_index(index) {
                app.wizard_step(|wizard| wizard.go(step));
            }
        })
    });
    o.on_skip(|| with_app(|app| app.wizard_close(Transition::Skip)));
    o.on_restart(|index| {
        with_app(move |app| app.open_wizard(Step::from_index(index).unwrap_or(Step::Library)))
    });
    o.on_toggle_source(|path, enabled| {
        with_app(move |app| app.toggle_source(Path::new(path.as_str()), enabled))
    });
    o.on_set_assets(|| with_app(App::set_assets));
    o.on_reset_assets(|| with_app(App::reset_assets));
    o.on_choose_output(|name| {
        with_app(move |app| {
            if let Some(wizard) = &mut app.wizard {
                wizard.output = Some(name.to_string());
            }
            app.refresh_wizard();
        })
    });
    o.on_refresh_outputs(|| {
        with_app(|app| {
            if let Some(link) = &app.link {
                link.refresh_outputs();
            }
        })
    });
    o.on_choose_pick(|index| {
        with_app(move |app| {
            let dir = usize::try_from(index)
                .ok()
                .and_then(|i| app.wizard_picks.get(i))
                .map(|&entry| app.entries[entry].dir.clone());
            if let Some(wizard) = &mut app.wizard {
                wizard.pick = dir;
            }
            app.refresh_wizard();
        })
    });
    o.on_apply_pick(|| with_app(App::apply_pick));
    // Pure: called while Slint moves the focus, it must not touch the app.
    o.on_wrap_focus(|edge| {
        onboarding::TrapEdge::from_code(edge)
            .map_or(onboarding::FocusStop::Next, onboarding::wrap_focus)
            .code()
    });
}

impl App {
    fn onboarding<R>(&self, f: impl FnOnce(&Onboarding<'_>) -> R) -> Option<R> {
        self.window()
            .map(|window| f(&window.global::<Onboarding>()))
    }

    /// The assets the engine gets: the folder chosen by hand while it still
    /// exists, else the one found in Steam.
    pub(super) fn assets(&self) -> Option<PathBuf> {
        library::assets(&self.steam, &self.prefs)
    }

    /// Library state, Steam roots and assets for the wizard, the catalog and
    /// the settings, after every scan or change of the assets.
    pub(super) fn refresh_library_state(&self) {
        let state = LibraryState::of(&self.steam, &self.entries);
        let roots: Vec<String> = self
            .steam
            .libraries
            .iter()
            .map(|p| wlr_gui::paths::shown(p, self.home.as_deref()))
            .collect();
        let assets = self.assets();
        let shown = assets
            .as_deref()
            .map(|p| wlr_gui::paths::shown(p, self.home.as_deref()))
            .unwrap_or_default();
        let origin = match (&assets, &self.prefs.assets_dir) {
            (None, _) => 0,
            (Some(used), Some(chosen)) if used == chosen => 2,
            (Some(_), _) => 1,
        };
        let scenes = self
            .entries
            .iter()
            .any(|e| e.meta.kind == wlr_gui::catalog::project::ProjectType::Scene);
        self.backend(|b| b.set_assets_dir(shown.as_str().into()));
        self.onboarding(|o| {
            o.set_library_state(state.code());
            o.set_steam_roots(roots.join(", ").into());
            o.set_assets_dir(shown.into());
            o.set_assets_origin(origin);
            o.set_assets_missing_scenes(assets.is_none() && scenes);
        });
    }

    /// After a scan: the first-run wizard opens by itself once per run while
    /// it is due (wlr_gui::onboarding::should_open).
    pub(super) fn open_wizard_after_scan(&mut self) {
        if self.wizard.is_some() {
            self.update_picks();
            self.refresh_wizard();
            return;
        }
        if self.wizard_shown {
            return;
        }
        let sources = library::sources(&self.steam, &self.prefs)
            .iter()
            .filter(|s| s.path.exists())
            .count();
        if onboarding::should_open(self.state.setup_done, sources) {
            self.open_wizard(Step::Library);
        }
    }

    /// Opens the wizard on `step` (first run, settings, catalog, demo).
    pub(super) fn open_wizard(&mut self, step: Step) {
        self.wizard_shown = true;
        let mut wizard = self.wizard.take().unwrap_or_default();
        wizard.go(step);
        self.wizard = Some(wizard);
        // The first stop is set before `open`: the wizard reads it when it appears.
        let sources = library::sources(&self.steam, &self.prefs)
            .iter()
            .filter(|s| s.path.exists())
            .count();
        let first = onboarding::focus_on_open(step, sources, self.assets().is_some());
        self.onboarding(|o| {
            o.set_first_focus(first.code());
            o.set_open(true);
        });
        self.refresh_library_state();
        self.update_picks();
        self.refresh_wizard();
    }

    /// `WLR_GUI_DEMO=wizard=N`.
    pub(super) fn demo_wizard(&mut self, step: Step) {
        self.wizard_demo_pick = step == Step::FirstWallpaper;
        self.open_wizard(step);
    }

    pub(super) fn wizard_step(&mut self, step: impl FnOnce(&mut Wizard) -> Transition) {
        let Some(wizard) = &mut self.wizard else {
            return;
        };
        match step(wizard) {
            Transition::Step(Step::Monitor) => {
                if let Some(link) = &self.link {
                    link.refresh_outputs();
                }
                self.refresh_wizard();
            }
            Transition::Step(Step::FirstWallpaper) => {
                self.update_picks();
                self.refresh_wizard();
            }
            Transition::Step(_) => self.refresh_wizard(),
            done @ (Transition::Finish | Transition::Skip) => self.wizard_close(done),
        }
    }

    /// Finished or skipped: the mark goes to `window.json`, the wizard closes.
    pub(super) fn wizard_close(&mut self, _how: Transition) {
        self.wizard = None;
        if let Some(batch) = self.wizard_apply.take() {
            self.feedback.refused(batch);
        }
        self.wizard_picks.clear();
        self.wizard_demo_pick = false;
        if !self.state.setup_done {
            self.state.setup_done = true;
            self.save_state();
        }
        self.onboarding(|o| {
            o.set_open(false);
            o.set_picks(ModelRc::default());
            o.set_applied(SharedString::new());
        });
    }

    /// Pushes the wizard's state to the window.
    pub(super) fn refresh_wizard(&mut self) {
        let connected: Vec<String> = self
            .views
            .iter()
            .filter(|v| v.is_connected())
            .map(|v| v.name.clone())
            .collect();
        let online = self.online;
        let busy = self.wizard_is_applying();
        if !busy {
            self.wizard_apply = None;
        }
        let Some(wizard) = &mut self.wizard else {
            return;
        };
        wizard.fit_output(&connected);
        let step = wizard.step.index();
        let output = wizard.output.clone().unwrap_or_default();
        let block = wizard.apply_block(online, busy);
        let pick = wizard.pick.clone();
        let index = pick
            .and_then(|dir| {
                self.wizard_picks
                    .iter()
                    .position(|&i| self.entries.get(i).is_some_and(|e| e.dir == dir))
            })
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(-1);
        let checking = !self.wizard_checking.is_empty();
        self.onboarding(|o| {
            o.set_step(step);
            o.set_output(output.into());
            o.set_apply_block(block.code());
            o.set_pick_index(index);
            o.set_picks_checking(checking);
        });
    }

    /// Recomputes the recommendations; asks the engine about more
    /// candidates while fewer than [`onboarding::PICKS`] are known.
    pub(super) fn update_picks(&mut self) {
        if self.wizard.is_none() {
            return;
        }
        let picks = onboarding::recommend(&self.entries, &self.compat, onboarding::PICKS);
        if picks.len() < onboarding::PICKS && self.online && self.wizard_checking.is_empty() {
            let jobs: Vec<InspectJob> = onboarding::unchecked_candidates(
                &self.entries,
                &self.compat,
                onboarding::PICK_CANDIDATES,
            )
            .into_iter()
            .map(|i| self.inspect_job(&self.entries[i]))
            .collect();
            for job in &jobs {
                self.wizard_checking.insert(job.project.clone());
                self.prefetching.insert(job.project.clone());
            }
            if let (Some(link), false) = (&self.link, jobs.is_empty()) {
                link.inspect_soon(jobs);
            }
        }
        if picks != self.wizard_picks {
            self.wizard_picks = picks;
            if let Some(wizard) = &mut self.wizard {
                let still_there = wizard.pick.as_ref().is_some_and(|dir| {
                    self.wizard_picks
                        .iter()
                        .any(|&i| self.entries.get(i).is_some_and(|e| &e.dir == dir))
                });
                if !still_there {
                    wizard.pick = None;
                }
            }
        }
        if self.wizard_demo_pick
            && let (Some(&first), Some(wizard)) = (self.wizard_picks.first(), &mut self.wizard)
        {
            wizard.pick = Some(self.entries[first].dir.clone());
            self.wizard_demo_pick = false;
        }
        self.refresh_picks();
        self.refresh_wizard();
    }

    /// The pick cards (titles, kinds, thumbnails as they arrive).
    pub(super) fn refresh_picks(&self) {
        let cards: Vec<PickData> = self
            .wizard_picks
            .iter()
            .map(|&i| {
                let entry = &self.entries[i];
                let image = self.images.get(&i);
                PickData {
                    title: entry.meta.title.as_str().into(),
                    kind: view::kind_code(entry.meta.kind),
                    still: image.cloned().unwrap_or_default(),
                    loaded: image.is_some(),
                }
            })
            .collect();
        self.onboarding(|o| o.set_picks(ModelRc::new(VecModel::from(cards))));
    }

    /// «Set» on the last step: the chosen wallpaper alone on the chosen monitor.
    pub(super) fn apply_pick(&mut self) {
        let busy = self.wizard_is_applying();
        let Some(wizard) = &self.wizard else {
            return;
        };
        if wizard.apply_block(self.online, busy) != ApplyBlock::Ready {
            return;
        }
        let (Some(output), Some(dir)) = (wizard.output.clone(), wizard.pick.clone()) else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|e| e.dir == dir) else {
            return;
        };
        let assets = self.assets();
        let content = self.inspected.get(&dir).map(assign::Content::of);
        let choice = onboarding::first_wallpaper(entry, &output, assets.as_deref(), content);
        let label = format!("{} → {output}", entry.meta.title);
        match onboarding::first_wallpaper_request(self.status.as_ref(), &choice) {
            Ok(request) => {
                if self
                    .send(request, Pending::FirstWallpaper { label })
                    .is_some()
                {
                    if let Some(wizard) = &mut self.wizard {
                        wizard.applied = false;
                    }
                    self.onboarding(|o| o.set_applied(SharedString::new()));
                }
                self.refresh_wizard();
            }
            Err(error) => self.error_toast(15, errors::assign_key(&error), &error.to_string()),
        }
    }

    fn wizard_is_applying(&self) -> bool {
        self.wizard_apply
            .is_some_and(|batch| self.feedback.is_waiting(batch))
    }

    /// Updates the last step on the outcome of its own «Set».
    pub(super) fn wizard_notice(&mut self, notice: &wlr_gui::apply_truth::Notice) {
        if let Some(label) = self
            .wizard
            .as_mut()
            .and_then(|wizard| wizard.apply_notice(notice))
        {
            self.onboarding(|o| o.set_applied(label.into()));
        }
    }

    /// A Steam source switched on or off (wizard and settings).
    pub(super) fn toggle_source(&mut self, path: &Path, enabled: bool) {
        if self.prefs.set_source_enabled(path, enabled) {
            self.save_prefs();
            self.refresh_sources();
            self.start_scan();
        }
    }

    /// «Use this folder» on the assets step.
    pub(super) fn set_assets(&mut self) {
        let text = self
            .onboarding(|o| o.get_assets_input().to_string())
            .unwrap_or_default();
        let typed = PathBuf::from(expand_home(text.trim()));
        match steam::assets_from_input(&typed).filter(|dir| wlr_gui::prefs::fits_file(dir)) {
            Some(dir) => {
                self.prefs.assets_dir = Some(dir);
                self.save_prefs();
                self.onboarding(|o| {
                    o.set_assets_error(false);
                    o.set_assets_input(SharedString::new());
                });
                self.assets_changed();
            }
            None => {
                self.onboarding(|o| o.set_assets_error(true));
            }
        }
    }

    /// «Use the one found in Steam».
    pub(super) fn reset_assets(&mut self) {
        if self.prefs.assets_dir.take().is_some() {
            self.save_prefs();
            self.assets_changed();
        }
        self.onboarding(|o| o.set_assets_error(false));
    }

    /// The assets folder changed: shown everywhere; `inspect` verdicts were
    /// made with the old one, so the selected wallpaper is asked again.
    pub(super) fn assets_changed(&mut self) {
        self.refresh_library_state();
        self.inspected.clear();
        self.inspect_selected();
    }
}
