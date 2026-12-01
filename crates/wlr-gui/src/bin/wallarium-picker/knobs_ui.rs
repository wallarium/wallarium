//! Colored composite sliders of the monitors page (`ui/multi_knob_slider.slint`)
//! for the checked monitors with a wallpaper.
//!
//! A child of the controller module, like `rate_ui`. The logic (rows, hits,
//! texts, the request) is in [`wlr_gui::knobs`] and [`wlr_gui::multi_knob`] and
//! tested there; this file moves events in and views out. A release or a key
//! sends one `set-assignment` of the touched monitors at once, without the
//! panel's «Apply»; the form takes what was sent as its new base
//! (`Form::committed`), so a later «Apply» neither reverts it nor conflicts
//! with it (decision `gui/multi-knob-slider`, «UI»).

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use wlr_control::protocol::{PowerMode, PowerPolicy};
use wlr_gui::{
    assign::Settings,
    errors,
    knobs::{self, HoverPart, Kind, Ranges, Row, RowView, Source},
    multi_edit::{Field, values_line},
    multi_knob::{Change, Face, Key, sector_path},
    playback,
};

use super::{APP, App, Pending, policy_modes_differ, with_app};
use crate::{
    AppWindow, DotList, KnobData, KnobListItem, KnobMark, KnobRowData, KnobSector, KnobsBackend,
    MonitorDot, view,
};

/// Track width assumed until the slider reports its own (logical px).
const DEFAULT_WIDTH: f64 = 300.0;

/// State of the monitor rows kept by the controller.
#[derive(Default)]
pub struct KnobsUi {
    rows: [Option<Row>; Kind::ALL.len()],
    /// Last visible summary of each mixed row, until the form is reset.
    mixed_lines: [SharedString; Kind::ALL.len()],
    sources: Vec<Source>,
    /// A screenshot drag (`split`, `snap`) put back after each refill.
    demo_drag: Option<String>,
}

/// Wires the callbacks of `KnobsBackend`.
pub fn wire(window: &AppWindow) {
    let k = window.global::<KnobsBackend>();
    k.on_pressed(|kind, x, y, w| {
        with_app(move |app| {
            app.knob_row(kind, |row| {
                row.set_width(f64::from(w));
                row.press(f64::from(x), f64::from(y));
            });
        });
    });
    k.on_moved(|kind, x, _| {
        with_app(move |app| {
            app.knob_row(kind, |row| row.move_to(f64::from(x)));
        });
    });
    k.on_released(|kind| {
        with_app(move |app| {
            let changes = app.knob_row(kind, Row::release).flatten();
            app.knob_commit(kind, changes);
        });
    });
    k.on_cancelled(|kind| {
        with_app(move |app| {
            app.knob_row(kind, Row::cancel);
        });
    });
    k.on_hovered(|kind, x, y, w| {
        with_app(move |app| {
            app.knob_row(kind, |row| {
                row.set_width(f64::from(w));
                row.hover(f64::from(x), f64::from(y));
            });
        });
    });
    k.on_left(|kind| {
        with_app(move |app| {
            app.knob_row(kind, Row::leave);
        });
    });
    // The key's answer decides whether focus moves on: run it now.
    k.on_key(|kind, code, shift| {
        let key = match code {
            0 => Key::Left,
            1 => Key::Right,
            2 => Key::Tab,
            3 => Key::BackTab,
            4 => Key::Escape,
            _ => return false,
        };
        let app = APP.with(|cell| cell.borrow().clone());
        let Some(app) = app else {
            return false;
        };
        let Ok(mut app) = app.try_borrow_mut() else {
            return false;
        };
        let outcome = app.knob_row(kind, |row| row.key(key, shift));
        let handled = outcome.as_ref().is_some_and(|o| o.handled);
        app.knob_commit(kind, outcome.and_then(|o| o.command));
        handled
    });
    k.on_step(|kind, index, up| {
        with_app(move |app| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            let changes = app
                .knob_row(kind, |row| row.step_knob(index, up, false))
                .flatten();
            app.knob_commit(kind, changes);
        });
    });
    k.on_pick(|kind, name| {
        with_app(move |app| {
            app.knob_row(kind, |row| row.pick(&name));
        });
    });
    k.on_preset(|kind, value| with_app(move |app| app.knob_preset(kind, f64::from(value))));
}

impl App {
    fn knobs_backend<R>(&self, f: impl FnOnce(&KnobsBackend<'_>) -> R) -> Option<R> {
        self.window()
            .map(|window| f(&window.global::<KnobsBackend>()))
    }

    /// Runs `f` on row `kind` and redraws it.
    fn knob_row<R>(&mut self, kind: i32, f: impl FnOnce(&mut Row) -> R) -> Option<R> {
        let index = usize::try_from(kind).ok()?;
        let row = self.knobs.rows.get_mut(index)?.as_mut()?;
        let out = f(row);
        let data = row_data(&row.view(), &mut self.knobs.mixed_lines[index]);
        self.knobs_backend(|k| {
            let rows = k.get_rows();
            if index < rows.row_count() {
                rows.set_row_data(index, data);
            }
        });
        Some(out)
    }

    /// A different checked set, Apply, or Reset starts new mixed-value slots.
    pub(super) fn reset_knob_mixed_lines(&mut self) {
        self.knobs.mixed_lines = Default::default();
    }

    /// Fills the rows from the form (the checked monitors' own settings).
    pub(super) fn refresh_knobs(&mut self) {
        let colors = knobs::colors(self.views.iter().map(|v| v.name.as_str()));
        let views = &self.views;
        let bases = self.form.bases();
        self.knobs.sources = knobs::sources_of(
            &self.form,
            |name| {
                views
                    .iter()
                    .find(|v| v.name == name)
                    .and_then(view::monitor_refresh_mhz)
            },
            |name| {
                bases
                    .and_then(|bases| bases.0.get(name))
                    .and_then(Option::as_ref)
                    .map_or(playback::NORMAL, playback::rate_of)
            },
        );
        let active = !self.knobs.sources.is_empty();
        let multiple = self.knobs.sources.len() > 1;
        let fps_presets: Vec<i32> = knobs::fps_presets(&self.knobs.sources).collect();
        let ranges = Ranges {
            fps: knobs::fps_range(&self.knobs.sources),
            rate: self.checked_rate_offer().range(),
            ..Ranges::default()
        };
        for kind in Kind::ALL {
            let slot = &mut self.knobs.rows[kind.index()];
            match kind.scale(&ranges).filter(|_| active) {
                None => *slot = None,
                Some(scale) => match slot {
                    Some(row) => row.update(scale, &self.knobs.sources, &colors),
                    None => {
                        *slot = Some(Row::new(
                            kind,
                            scale,
                            DEFAULT_WIDTH,
                            &self.knobs.sources,
                            &colors,
                        ));
                    }
                },
            }
        }
        let checked: Vec<MonitorDot> = self
            .checked()
            .into_iter()
            .map(|name| MonitorDot {
                color: colors
                    .get(&name)
                    .map_or(0, |&c| i32::try_from(c).unwrap_or(0)),
                name: name.into(),
            })
            .collect();
        let fields: Vec<(usize, view::Fields)> = self
            .knobs
            .sources
            .iter()
            .map(|s| {
                (
                    colors.get(&s.name).copied().unwrap_or(0),
                    view::fields_of(&s.settings),
                )
            })
            .collect();
        let dots = |segments: usize, pick: fn(&view::Fields) -> i32| -> ModelRc<DotList> {
            let values: Vec<(usize, i32)> = fields.iter().map(|(c, f)| (*c, pick(f))).collect();
            let lists: Vec<DotList> = knobs::segment_dots(&values, segments)
                .into_iter()
                .map(|colors| DotList {
                    colors: ModelRc::new(VecModel::from(
                        colors
                            .into_iter()
                            .map(|c| i32::try_from(c).unwrap_or(0))
                            .collect::<Vec<_>>(),
                    )),
                })
                .collect();
            ModelRc::new(VecModel::from(lists))
        };
        if let Some(state) = self.knobs.demo_drag.clone() {
            self.knobs_demo_apply(&state);
        }
        let rows: Vec<KnobRowData> = self
            .knobs
            .rows
            .iter()
            .zip(&mut self.knobs.mixed_lines)
            .map(|(row, mixed_line)| {
                row.as_ref()
                    .map(|r| row_data(&r.view(), mixed_line))
                    .unwrap_or_default()
            })
            .collect();
        let presentation = dots(2, |f| f.presentation);
        let occluded = dots(3, |f| f.occluded.0);
        let fullscreen = dots(3, |f| f.fullscreen.0);
        self.knobs_backend(|k| {
            k.set_active(active);
            k.set_multiple(multiple);
            k.set_fps_presets(ModelRc::new(VecModel::from(fps_presets)));
            k.set_rows(ModelRc::new(VecModel::from(rows)));
            k.set_checked(ModelRc::new(VecModel::from(checked)));
            k.set_presentation_dots(presentation);
            k.set_occluded_dots(occluded);
            k.set_fullscreen_dots(fullscreen);
        });
    }

    /// A preset button of row `kind`: move the monitors that need a change.
    fn knob_preset(&mut self, kind: i32, value: f64) {
        let Some(index) = usize::try_from(kind).ok() else {
            return;
        };
        let Some(row) = self.knobs.rows.get(index).and_then(Option::as_ref) else {
            return;
        };
        let changes = if row.kind() == Kind::FrameRate {
            knobs::fps_preset_changes(&self.knobs.sources, value)
        } else {
            self.knobs
                .sources
                .iter()
                .filter(|s| {
                    row.monitor_value(&s.name)
                        .is_some_and(|v| (v - value).abs() > 1e-6)
                })
                .map(|s| Change {
                    monitor: s.name.clone(),
                    value,
                })
                .collect()
        };
        self.knob_commit(kind, (!changes.is_empty()).then_some(changes));
    }

    /// Sends what a release, a key or a preset changed: one request.
    fn knob_commit(&mut self, kind: i32, changes: Option<Vec<Change>>) {
        let (Some(changes), Some(kind)) = (
            changes,
            usize::try_from(kind).ok().and_then(Kind::from_index),
        ) else {
            return;
        };
        if !self.online {
            self.refresh_knobs();
            return;
        }
        let request = knobs::command(
            kind,
            &changes,
            &self.knobs.sources,
            self.status.as_ref(),
            self.form.bases(),
        );
        match request {
            Ok(request) => {
                let edits = knobs::edits(kind, &changes, &self.knobs.sources);
                self.knob_sent(kind, &edits, &request);
                if kind == Kind::Rate {
                    self.record_rate_choice(&request);
                }
                let output = changes
                    .iter()
                    .map(|c| c.monitor.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                self.send(request, Pending::Knob { output });
            }
            Err(error) => self.error_toast(15, errors::assign_key(&error), &error.to_string()),
        }
        self.refresh_knobs();
    }

    /// «Multiple of the monitor rate»: sends each monitor's converted cap or divisor.
    pub(super) fn knobs_multiple(&mut self, on: bool) {
        if self.knobs.sources.is_empty() {
            return;
        }
        let edits = knobs::multiple_edits(&self.knobs.sources, on);
        if edits.is_empty() || !self.online {
            self.knob_field_fields(Kind::FrameRate);
            return;
        }
        match knobs::settings_command(self.status.as_ref(), &edits, self.form.bases()) {
            Ok(request) => {
                self.knob_sent(Kind::FrameRate, &edits, &request);
                let output = edits
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                self.send(request, Pending::Knob { output });
            }
            Err(error) => self.error_toast(15, errors::assign_key(&error), &error.to_string()),
        }
        self.refresh_knobs();
    }

    /// The form takes what a knob sent; the field's controls follow it.
    fn knob_sent(
        &mut self,
        kind: Kind,
        edits: &[(String, Settings)],
        request: &wlr_control::protocol::Request,
    ) {
        self.form.committed(edits, request);
        if edits.is_empty() {
            return;
        }
        self.knob_field_fields(kind);
        self.settings_edited();
    }

    /// Sets the controls of `kind`'s field to the form (its «different»
    /// mark and values), leaving the other fields' unsaved edits alone.
    fn knob_field_fields(&self, kind: Kind) {
        let loaded = self.form.loaded().cloned().unwrap_or_default();
        let f = view::fields_of(&loaded);
        let mixed = self.form.mixed().clone();
        let own = self.form.own();
        let modes_differ = own.windows(2).any(|w| w[0].1.fps_mode != w[1].1.fps_mode);
        self.backend(|b| match kind {
            Kind::FrameRate => {
                b.set_mixed_frame(mixed.contains(&Field::FrameRate));
                b.set_mixed_frame_mode(modes_differ);
                b.set_edit_fps(f.fps);
                b.set_edit_fps_mode(f.fps_mode);
                b.set_edit_divisor(f.divisor);
            }
            Kind::Occluded => {
                if b.get_edit_occ_mode() == 1
                    && own
                        .iter()
                        .any(|(_, s)| s.occluded.mode != PowerMode::Reduce)
                {
                    // The user selected Reduce for outputs the knob did not touch.
                    b.set_mixed_occ(false);
                    return;
                }
                b.set_mixed_occ(mixed.contains(&Field::Occluded));
                if mixed.contains(&Field::Occluded) {
                    b.set_mixed_occ_values(values_line(Field::Occluded, own).into());
                }
                b.set_edit_occ_mode(if policy_modes_differ(own, |s| &s.occluded) {
                    -1
                } else {
                    f.occluded.0
                });
                b.set_edit_occ_fps(f.occluded.1);
            }
            Kind::Fullscreen => {
                if b.get_edit_fs_mode() == 1
                    && own
                        .iter()
                        .any(|(_, s)| s.fullscreen.mode != PowerMode::Reduce)
                {
                    b.set_mixed_fs(false);
                    return;
                }
                b.set_mixed_fs(mixed.contains(&Field::Fullscreen));
                if mixed.contains(&Field::Fullscreen) {
                    b.set_mixed_fs_values(values_line(Field::Fullscreen, own).into());
                }
                b.set_edit_fs_mode(if policy_modes_differ(own, |s| &s.fullscreen) {
                    -1
                } else {
                    f.fullscreen.0
                });
                b.set_edit_fs_fps(f.fullscreen.1);
            }
            Kind::Rate => {}
        });
    }

    /// A panel policy mode change preserves the cap already set by each knob.
    pub(super) fn settings_edits(&self, edited: &Settings) -> Vec<(String, Settings)> {
        let mut edits = self.form.edits(edited, &self.still_mixed());
        for ((_, settings), (_, own)) in edits.iter_mut().zip(self.form.own()) {
            for (policy, before) in [
                (&mut settings.occluded, &own.occluded),
                (&mut settings.fullscreen, &own.fullscreen),
            ] {
                if policy.mode == PowerMode::Reduce {
                    *policy = PowerPolicy::reduce(
                        before
                            .reduce_fps()
                            .unwrap_or(PowerPolicy::DEFAULT_REDUCE_FPS),
                    );
                }
            }
        }
        edits
    }

    /// `WLR_GUI_DEMO=knobs=STATE:A,B`: the frame-rate row frozen in a state
    /// for screenshots (`hover-center`, `split`, `selected`, `snap`).
    pub(super) fn knobs_demo(&mut self, state: &str) {
        if matches!(state, "split" | "snap") {
            self.knobs.demo_drag = Some(state.to_owned());
        }
        self.knobs_demo_apply(state);
        let Some(row) = self.knobs.rows[Kind::FrameRate.index()].as_ref() else {
            return;
        };
        let data = row_data(
            &row.view(),
            &mut self.knobs.mixed_lines[Kind::FrameRate.index()],
        );
        self.knobs_backend(|k| {
            let rows = k.get_rows();
            rows.set_row_data(Kind::FrameRate.index(), data);
        });
    }

    fn knobs_demo_apply(&mut self, state: &str) {
        let Some(row) = self.knobs.rows[Kind::FrameRate.index()].as_mut() else {
            return;
        };
        let xs: Vec<f64> = row
            .view()
            .knobs
            .iter()
            .map(|k| k.t * DEFAULT_WIDTH)
            .collect();
        match (state, xs.as_slice()) {
            ("hover-center", [x, ..]) => row.hover(*x, 0.0),
            ("split", [x, ..]) => {
                row.press(*x + knobs::KNOB_RADIUS * 0.7, 0.0);
                row.move_to(*x + 40.0);
            }
            ("selected", _) => {
                row.key(Key::Tab, false);
            }
            ("snap", [a, b, ..]) => {
                row.press(*b, 0.0);
                row.move_to(*a + 5.0);
            }
            _ => {}
        }
    }
}

fn retained_mixed_line(last: &mut SharedString, current: &str) -> SharedString {
    if !current.is_empty() && last.as_str() != current {
        *last = current.into();
    }
    last.clone()
}

fn row_data(view: &RowView, mixed_line: &mut SharedString) -> KnobRowData {
    let int = |v: usize| i32::try_from(v).unwrap_or(0);
    let drawn: Vec<KnobData> = view
        .knobs
        .iter()
        .map(|k| {
            let v = &k.view;
            let sectors: Vec<KnobSector> = match v.face {
                Face::Sectors(n) => (0..n)
                    .map(|i| KnobSector {
                        path: sector_path(i, n, knobs::KNOB_RADIUS).into(),
                        color: int(v.colors[i]),
                    })
                    .collect(),
                Face::Counter(_) | Face::Simple => Vec::new(),
            };
            let marks: Vec<KnobMark> = v
                .labels
                .iter()
                .zip(&v.colors)
                .map(|(text, &c)| KnobMark {
                    text: text.as_str().into(),
                    color: int(c),
                })
                .collect();
            KnobData {
                t: k.t as f32,
                simple: v.face == Face::Simple,
                grip: matches!(v.face, Face::Sectors(n) if n >= 2),
                numeric_value: v.value as f32,
                sectors: ModelRc::new(VecModel::from(sectors)),
                counter: match v.face {
                    Face::Counter(n) => int(n),
                    Face::Sectors(_) | Face::Simple => 0,
                },
                marks: ModelRc::new(VecModel::from(marks)),
                selected: v.selected,
                dragging: v.dragging,
                snap_target: v.snap_target,
                hover: match k.hover {
                    HoverPart::None => 0,
                    HoverPart::Center => 1,
                    HoverPart::Sector(_) => 2,
                },
                label: k.label.as_str().into(),
                value: k.value.as_str().into(),
            }
        })
        .collect();
    let list: Vec<KnobListItem> = view
        .list
        .iter()
        .map(|(name, c)| KnobListItem {
            name: name.as_str().into(),
            color: int(*c),
        })
        .collect();
    let (tooltip, tooltip_t) = view
        .tooltip
        .as_ref()
        .map_or((SharedString::new(), 0.0), |(text, t)| {
            (text.as_str().into(), *t as f32)
        });
    let (path, path_from, path_to) = view
        .path
        .map_or((false, 0.0, 0.0), |(a, b)| (true, a as f32, b as f32));
    KnobRowData {
        knobs: ModelRc::new(VecModel::from(drawn)),
        mixed: view.mixed,
        value_text: view.value_text.as_str().into(),
        values_line: retained_mixed_line(mixed_line, &view.values_line),
        tooltip,
        tooltip_t,
        path,
        path_from,
        path_to,
        snap: view.snap,
        list: ModelRc::new(VecModel::from(list)),
    }
}

#[cfg(test)]
mod tests {
    use super::retained_mixed_line;
    use slint::SharedString;

    #[test]
    fn a_merged_row_keeps_its_last_mixed_values_until_the_slot_resets() {
        let mut slot = SharedString::new();
        assert!(retained_mixed_line(&mut slot, "").is_empty());
        let original = "HDMI-A-1: 60 fps · DP-1: 30 fps";
        assert_eq!(retained_mixed_line(&mut slot, original).as_str(), original);
        let changed = "HDMI-A-1: 60 fps · DP-1: 45 fps";
        assert_eq!(retained_mixed_line(&mut slot, changed).as_str(), changed);
        assert_eq!(retained_mixed_line(&mut slot, "").as_str(), changed);

        slot = SharedString::new();
        assert!(retained_mixed_line(&mut slot, "").is_empty());
    }
}
