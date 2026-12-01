//! Accessibility in the window (`ui/a11y.slint`): the colour theme, the font
//! scale and the arrow keys of the desktop map.
//!
//! A child of the controller module like `onboarding_ui.rs`. The logic (the
//! choice, its resolution against the desktop, the portal) is in
//! [`wlr_gui::a11y`] and tested there.

use std::cell::Cell;

use slint::{ComponentHandle, Model};
use wlr_gui::a11y::{self, FontScale, MapDirection, MapRect, Scheme, ThemeChoice};
use wlr_gui::frames::{self, Pill};

use super::{App, post, with_app};
use crate::{A11y, AppWindow, Theme};

thread_local! {
    /// The desktop's light/dark preference as last reported (UI thread only).
    static SYSTEM_SCHEME: Cell<Option<Scheme>> = const { Cell::new(None) };
}

/// Wires the appearance callbacks and starts following the desktop's scheme.
pub fn wire(window: &AppWindow) {
    let a = window.global::<A11y>();
    a.on_theme_chosen(|index| with_app(move |app| app.theme_chosen(index)));
    a.on_scale_chosen(|index| with_app(move |app| app.scale_chosen(index)));
    a.on_map_step(|monitors, from, code| {
        let rects: Vec<MapRect> = monitors
            .iter()
            .map(|m| MapRect {
                x: m.x,
                y: m.y,
                w: m.w,
                h: m.h,
            })
            .collect();
        let from_index = usize::try_from(from).ok();
        MapDirection::from_code(code)
            .and_then(|direction| a11y::step_on_map(&rects, from_index, direction))
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(from)
    });
    a.on_fps_pill(|tile_w, tile_h, full_w, short_w, badge_w| {
        match frames::pill(
            f64::from(tile_w),
            f64::from(tile_h),
            f64::from(full_w),
            f64::from(short_w),
            f64::from(badge_w),
        ) {
            Pill::None => 0,
            Pill::Full => 1,
            Pill::Short => 2,
        }
    });
    a11y::watch_system_scheme(|scheme| {
        post(move |app| {
            SYSTEM_SCHEME.set(scheme);
            app.apply_appearance();
        });
    });
}

impl App {
    /// Puts the saved appearance into the window: the switches and the theme.
    pub(super) fn apply_appearance(&self) {
        let Some(window) = self.window() else {
            return;
        };
        let scheme = self.prefs.theme.resolve(SYSTEM_SCHEME.get());
        let theme = window.global::<Theme>();
        theme.set_dark(scheme.is_dark());
        theme.set_font_scale(self.prefs.font_scale.factor());
        let a = window.global::<A11y>();
        a.set_theme_choice(self.prefs.theme.index());
        a.set_scale_index(self.prefs.font_scale.index());
    }

    /// The settings' text size switch: saves it and relays out at once.
    pub fn scale_chosen(&mut self, index: i32) {
        let Some(scale) = FontScale::from_index(index) else {
            return;
        };
        if scale != self.prefs.font_scale {
            self.prefs.font_scale = scale;
            self.save_prefs();
        }
        self.apply_appearance();
    }

    /// The settings' theme switch: saves the choice and repaints at once.
    pub fn theme_chosen(&mut self, index: i32) {
        let Some(choice) = ThemeChoice::from_index(index) else {
            return;
        };
        if choice != self.prefs.theme {
            self.prefs.theme = choice;
            self.save_prefs();
        }
        self.apply_appearance();
    }
}
