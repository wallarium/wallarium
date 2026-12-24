//! Conversions from the logic model to the Slint structs of `ui/backend.slint`.

use slint::{Color, Image, Model, ModelRc, SharedString, VecModel};
use wlr_control::protocol::{
    FpsMode, IdlePolicy, ManagerPower, PowerEffect, PowerMode, PowerPolicy, PowerState,
    PresentationMode, Stage, VideoColor,
};
use wlr_gui::{
    absent,
    assign::Settings,
    catalog::{
        compat::{Compat, UnsupportedReason},
        project::{ContentRating, ProjectType},
        scan::{CatalogEntry, EntrySource},
    },
    desktop_warning::DesktopView,
    errors::ErrorKey,
    layout::Rect,
    model::{Headline, OutputView, Tone},
    page_note::PageNote,
    properties::{self, PathKind, Property, PropertyKind},
    rejected::Rejection,
};

use crate::{DesktopInfo, MonitorData, PageInfo, PropRow, RejectedData};

/// Updates rows in place so Slint keeps the repeater delegates for existing indices.
pub fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let old_len = model.row_count();
    let new_len = rows.len();
    let mut rows = rows.into_iter();

    for (index, row) in rows.by_ref().take(old_len).enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
    for index in (new_len..old_len).rev() {
        model.remove(index);
    }
    for row in rows {
        model.push(row);
    }
}

pub fn reuse_desktop_notices(model: &VecModel<MonitorData>, index: usize, row: &mut MonitorData) {
    // ModelRc equality compares identity, so reuse the model when its codes match.
    if row.desktop.present
        && let Some(previous) = model.row_data(index)
        && previous.name == row.name
        && previous.desktop.present
        && previous
            .desktop
            .notices
            .iter()
            .eq(row.desktop.notices.iter())
    {
        row.desktop.notices = previous.desktop.notices;
    }
}

pub fn strings(items: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    let items: Vec<SharedString> = items.into_iter().map(Into::into).collect();
    ModelRc::new(VecModel::from(items))
}

pub fn kind_code(kind: ProjectType) -> i32 {
    match kind {
        ProjectType::Scene => 0,
        ProjectType::Video => 1,
        ProjectType::Web => 2,
        ProjectType::Preset => 3,
        ProjectType::Application => 4,
        ProjectType::Unknown => 5,
    }
}

pub fn rating_code(rating: ContentRating) -> i32 {
    match rating {
        ContentRating::Everyone => 0,
        ContentRating::Questionable => 1,
        ContentRating::Mature => 2,
        ContentRating::Unrated => 3,
    }
}

pub fn source_code(source: EntrySource) -> i32 {
    match source {
        EntrySource::Workshop => 0,
        EntrySource::MyProjects => 1,
        EntrySource::UserFolder => 2,
    }
}

pub fn compat_code(compat: &Compat) -> i32 {
    match compat {
        Compat::Unknown => 0,
        Compat::Supported => 1,
        Compat::Partial { .. } => 2,
        Compat::Unsupported { .. } => 3,
    }
}

/// Reason code and note shown on a card under the pointer (see `CardData`).
pub fn compat_note(compat: &Compat) -> (i32, String) {
    match compat {
        Compat::Partial { reasons } => (0, reasons.first().cloned().unwrap_or_default()),
        Compat::Unsupported { reason } => match reason {
            UnsupportedReason::Application => (1, String::new()),
            UnsupportedReason::UnknownType => (2, String::new()),
            UnsupportedReason::MissingDependency { id } => (3, id.clone()),
            UnsupportedReason::BrowserPackage => (5, String::new()),
            UnsupportedReason::Engine { reason, .. } => (0, reason.clone()),
        },
        Compat::Unknown | Compat::Supported => (0, String::new()),
    }
}

pub fn unsupported_detail(compat: &Compat) -> (i32, String) {
    match compat {
        Compat::Unsupported { reason } => match reason {
            UnsupportedReason::Application => (1, String::new()),
            UnsupportedReason::UnknownType => (2, String::new()),
            UnsupportedReason::MissingDependency { id } => (3, id.clone()),
            UnsupportedReason::BrowserPackage => (5, String::new()),
            UnsupportedReason::Engine { reason, .. } => (4, reason.clone()),
        },
        _ => (0, String::new()),
    }
}

pub fn stage_code(stage: Stage) -> i32 {
    match stage {
        Stage::Stopped => 0,
        Stage::WaitingForOutput => 1,
        Stage::PreparingContent => 2,
        Stage::Preparing => 3,
        Stage::Prepared => 4,
        Stage::Activating => 5,
        Stage::Active => 6,
        Stage::Retiring => 7,
        Stage::Failed => 8,
        Stage::RecoveryRequired => 9,
    }
}

/// The Slint code of a headline (`Backend.headline`).
pub fn headline_code(headline: Headline) -> i32 {
    match headline {
        Headline::None => 0,
        Headline::NeedsRecovery => 1,
        Headline::Failed => 2,
        Headline::Running => 3,
        Headline::Starting => 4,
        Headline::Stopping => 5,
        Headline::Stopped => 6,
        Headline::Restarting => 7,
    }
}

pub fn tone_code(tone: Tone) -> i32 {
    match tone {
        Tone::Idle => 0,
        Tone::Busy => 1,
        Tone::Active => 2,
        Tone::Paused => 3,
        Tone::Warning => 4,
        Tone::Error => 5,
    }
}

/// The Slint row of a monitor.
/// How a monitor is marked on the map besides its own state.
#[derive(Debug, Clone, Copy)]
pub struct MonitorMarks<'a> {
    /// Chosen as an apply target (details panel).
    pub selected: bool,
    /// Its rejected assignment and the wallpaper's library title, if known.
    pub rejected: Option<(&'a Rejection, Option<&'a str>)>,
    /// Its wallpaper is a Web one and the browser package is missing.
    pub needs_browser: bool,
    /// Palette index ([`wlr_gui::knobs::colors`]).
    pub color: usize,
}

/// The Slint banner of a rejected assignment ([`wlr_gui::rejected`]).
pub fn rejected(rejection: Option<(&Rejection, Option<&str>)>) -> RejectedData {
    let Some((rejection, title)) = rejection else {
        return RejectedData::default();
    };
    RejectedData {
        key: rejection.key.index(),
        title: title
            .map_or_else(|| rejection.folder_name(), str::to_owned)
            .into(),
        project: rejection.project.display().to_string().into(),
        detail: rejection.message.as_str().into(),
    }
}

pub fn monitor(
    view: &OutputView,
    rect: Rect,
    marks: MonitorMarks,
    wallpaper: Option<(&CatalogEntry, Image)>,
) -> MonitorData {
    let info = view.info.as_ref();
    let resolution = info
        .and_then(|info| info.physical)
        .or_else(|| view.status.as_ref().and_then(|s| s.physical))
        .map(|p| format!("{}×{}", p.width, p.height))
        .unwrap_or_default();
    let desired = view.desired();
    let (wallpaper_title, wallpaper_thumb) = match (wallpaper, desired) {
        (Some((entry, image)), _) => (entry.meta.title.clone(), image),
        (None, Some(assignment)) => (
            assignment
                .project
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            Image::default(),
        ),
        (None, None) => (String::new(), Image::default()),
    };
    let power = power_codes(view.power());
    let (error_key, error) = view.problem_shown().map_or_else(
        || (ErrorKey::None.index(), SharedString::default()),
        |shown| {
            let key = if marks.needs_browser {
                shown.key.without_browser_package()
            } else {
                shown.key
            };
            (key.index(), shown.detail.into())
        },
    );
    let fps = wlr_gui::frames::tile(view);
    MonitorData {
        name: view.name.as_str().into(),
        title: view.title().into(),
        x: rect.x,
        y: rect.y,
        w: rect.width,
        h: rect.height,
        selected: marks.selected,
        connected: view.is_connected(),
        tone: tone_code(view.tone()),
        stage: stage_code(view.stage()),
        paused_manual: view.is_paused_manually(),
        paused_auto: view.is_paused_automatically(),
        has_wallpaper: desired.is_some(),
        absent: view
            .status
            .as_ref()
            .map(absent::line)
            .unwrap_or_default()
            .into(),
        wallpaper_title: wallpaper_title.into(),
        wallpaper_thumb,
        resolution: resolution.into(),
        refresh: monitor_refresh_mhz(view).map_or(0.0, |mhz| mhz as f32 / 1000.0),
        fps: fps.full.into(),
        fps_short: fps.short.into(),
        fps_below: fps.below,
        fps_description: fps.description.into(),
        scale: info.map_or(1.0, |info| info.scale) as f32,
        error_key,
        error,
        desktop: desktop_info(view),
        page: page_info(view),
        power_effect: power.0,
        power_cap: power.1,
        power_reason: power.2,
        reconfiguring: view.reconfiguring(),
        restarts_itself: view.restarts_itself(),
        failed: view.failed(),
        rejected: rejected(marks.rejected),
        process: view
            .status
            .as_ref()
            .map(wlr_gui::process::short)
            .unwrap_or_default()
            .into(),
        color: i32::try_from(marks.color).unwrap_or(0),
    }
}

/// Status carries refresh changes between desktop output list requests.
pub fn monitor_refresh_mhz(view: &OutputView) -> Option<u32> {
    view.status
        .as_ref()
        .and_then(|status| status.refresh_mhz)
        .or_else(|| view.refresh_mhz())
}

/// The X11 desktop profile of a monitor (`ui/desktop_warning.slint`).
fn desktop_info(view: &OutputView) -> DesktopInfo {
    DesktopView::of_output(view.status.as_ref()).map_or_else(DesktopInfo::default, |d| {
        DesktopInfo {
            present: true,
            manager: d.manager_code(),
            rule: d.rule_code(),
            notices: ModelRc::new(VecModel::from(
                d.notices.iter().map(|n| n.code()).collect::<Vec<i32>>(),
            )),
            codes: d.codes.into(),
        }
    })
}

/// The page of a web wallpaper on a monitor (`ui/page_note.slint`).
fn page_info(view: &OutputView) -> PageInfo {
    let note = PageNote::of_output(view.status.as_ref());
    PageInfo {
        restarting: note.restarting,
        problem: note.problem_code(),
        file: note.file.into(),
        network: note.network,
        origins: note.origins.into(),
    }
}

/// The Slint row of a property.
pub fn prop_row(property: &Property, resettable: bool) -> PropRow {
    let mut row = PropRow {
        name: property.name.as_str().into(),
        label: property.label.as_str().into(),
        kind: properties::ui_kind(&property.kind),
        value: 0.0,
        minimum: 0.0,
        maximum: 1.0,
        step: 0.0,
        precision: 0,
        number_field: false,
        checked: false,
        color: Color::from_rgb_u8(255, 255, 255),
        options: strings(Vec::<SharedString>::new()),
        selected: -1,
        text: SharedString::new(),
        hint: SharedString::new(),
        path_kind: 0,
        resettable: resettable
            && !matches!(
                &property.kind,
                PropertyKind::Label | PropertyKind::Unknown { .. }
            ),
    };
    match &property.kind {
        PropertyKind::Slider {
            min,
            max,
            step,
            precision,
            number_field,
            value,
        } => {
            row.value = *value as f32;
            row.minimum = *min as f32;
            row.maximum = *max as f32;
            row.step = *step as f32;
            row.precision = i32::from(*precision);
            row.number_field = *number_field;
        }
        PropertyKind::Bool { value } => {
            row.checked = *value;
        }
        PropertyKind::Color { rgb } => {
            let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            row.color = Color::from_rgb_u8(byte(rgb[0]), byte(rgb[1]), byte(rgb[2]));
        }
        PropertyKind::Combo { options, selected } => {
            row.options = strings(options.iter().map(|o| o.label.as_str()));
            row.selected = selected.and_then(|s| i32::try_from(s).ok()).unwrap_or(-1);
        }
        PropertyKind::TextInput { value } => {
            row.text = value.as_str().into();
        }
        PropertyKind::Label => {}
        PropertyKind::Unknown { type_name } => {
            row.text = type_name.as_str().into();
        }
        PropertyKind::Path { kind, hint, value } => {
            row.path_kind = match kind {
                PathKind::File => 0,
                PathKind::Directory => 1,
                PathKind::SceneTexture => 2,
            };
            row.hint = hint.as_deref().unwrap_or_default().into();
            row.text = value.as_deref().unwrap_or_default().into();
        }
    }
    row
}

pub fn fps_mode_code(mode: &FpsMode) -> i32 {
    match mode {
        FpsMode::Cap => 0,
        FpsMode::RefreshDivisor => 1,
    }
}

pub fn fps_mode_from(code: i32) -> FpsMode {
    match code {
        1 => FpsMode::RefreshDivisor,
        _ => FpsMode::Cap,
    }
}

pub fn presentation_code(mode: &PresentationMode) -> i32 {
    match mode {
        PresentationMode::Source => 0,
        PresentationMode::Fixed => 1,
    }
}

pub fn presentation_from(code: i32) -> PresentationMode {
    if code == 1 {
        PresentationMode::Fixed
    } else {
        PresentationMode::Source
    }
}

/// Edit fields of the monitors page.
pub struct Fields {
    pub fps: f32,
    pub fps_mode: i32,
    pub divisor: i32,
    pub presentation: i32,
    pub pointer: bool,
    pub video_cpu: bool,
    pub occluded: (i32, f32),
    pub fullscreen: (i32, f32),
    /// Placement mode code (`wlr_gui::fit::mode_code`) and the loaded
    /// position, which the card does not edit.
    pub fit: (i32, wlr_control::protocol::Position),
}

/// Edit fields showing `settings`.
pub fn fields_of(settings: &Settings) -> Fields {
    Fields {
        fps: settings.fps as f32,
        fps_mode: fps_mode_code(&settings.fps_mode),
        divisor: i32::from(settings.divisor),
        presentation: presentation_code(&settings.presentation),
        pointer: settings.pointer,
        video_cpu: settings.video_color == VideoColor::Cpu,
        occluded: policy_code(&settings.occluded),
        fullscreen: policy_code(&settings.fullscreen),
        fit: (
            wlr_gui::fit::mode_code(&settings.fit.mode),
            settings.fit.position,
        ),
    }
}

/// Power policy from a mode code (0 off, 1 reduce, 2 pause) and a reduce cap.
pub fn policy_from(mode: i32, fps: f32) -> PowerPolicy {
    match mode {
        1 => PowerPolicy::reduce(wlr_gui::limits::fps_from_ui(fps)),
        2 => PowerPolicy::PAUSE,
        _ => PowerPolicy::OFF,
    }
}

/// Mode code and reduce cap of a policy.
pub fn policy_code(policy: &PowerPolicy) -> (i32, f32) {
    let fps = policy.fps.unwrap_or(PowerPolicy::DEFAULT_REDUCE_FPS) as f32;
    match policy.mode {
        PowerMode::Off => (0, fps),
        PowerMode::Reduce => (1, fps),
        PowerMode::Pause => (2, fps),
    }
}

/// Settings from the edit fields of the monitors page.
pub fn settings_from_fields(fields: &Fields) -> Settings {
    Settings {
        fps: wlr_gui::limits::fps_from_ui(fields.fps),
        fps_mode: fps_mode_from(fields.fps_mode),
        divisor: u8::try_from(fields.divisor.clamp(1, 8)).unwrap_or(1),
        presentation: presentation_from(fields.presentation),
        pointer: fields.pointer,
        video_color: if fields.video_cpu {
            VideoColor::Cpu
        } else {
            VideoColor::Gpu
        },
        occluded: policy_from(fields.occluded.0, fields.occluded.1),
        fullscreen: policy_from(fields.fullscreen.0, fields.fullscreen.1),
        fit: wlr_gui::fit::FitChoice::new(wlr_gui::fit::mode_from(fields.fit.0), fields.fit.1),
    }
}

/// Edit fields of the machine-wide power policies (settings page): mode code
/// and reduce cap of each, and the idle delay in seconds.
pub struct GlobalFields {
    pub idle: (i32, f32),
    pub idle_after: i32,
    pub locked: (i32, f32),
    pub battery: (i32, f32),
}

/// Edit fields showing `power` (absent keys as the protocol's defaults,
/// `ManagerPower::*_or_default`).
pub fn global_fields_of(power: &ManagerPower) -> GlobalFields {
    let idle = power.idle_or_default();
    GlobalFields {
        idle: policy_code(&idle.policy()),
        idle_after: i32::try_from(idle.after_s_or_default()).unwrap_or(i32::MAX),
        locked: policy_code(&power.locked_or_default()),
        battery: policy_code(&power.battery_or_default()),
    }
}

/// The policies to send from the edit fields.
pub fn global_power_from(fields: &GlobalFields) -> ManagerPower {
    let idle = policy_from(fields.idle.0, fields.idle.1);
    let after = wlr_gui::limits::after_s_from_ui(fields.idle_after);
    ManagerPower {
        idle: Some(IdlePolicy {
            mode: idle.mode,
            fps: idle.fps,
            after_s: Some(after),
        }),
        locked: Some(policy_from(fields.locked.0, fields.locked.1)),
        battery: Some(policy_from(fields.battery.0, fields.battery.1)),
    }
}

#[cfg(test)]
mod sync_rows_tests {
    use std::{cell::RefCell, pin::Pin};

    use slint::{
        Model, VecModel,
        private_unstable_api::re_exports::{ModelChangeListener, ModelChangeListenerContainer},
    };

    use super::sync_rows;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Changed(usize),
        Added(usize, usize),
        Removed(usize, usize),
        Reset,
    }

    #[derive(Default)]
    struct Listener {
        events: RefCell<Vec<Event>>,
    }

    impl ModelChangeListener for Listener {
        fn row_changed(self: Pin<&Self>, row: usize) {
            self.events.borrow_mut().push(Event::Changed(row));
        }

        fn row_added(self: Pin<&Self>, index: usize, count: usize) {
            self.events.borrow_mut().push(Event::Added(index, count));
        }

        fn row_removed(self: Pin<&Self>, index: usize, count: usize) {
            self.events.borrow_mut().push(Event::Removed(index, count));
        }

        fn reset(self: Pin<&Self>) {
            self.events.borrow_mut().push(Event::Reset);
        }
    }

    fn observe(model: &VecModel<i32>) -> Pin<Box<ModelChangeListenerContainer<Listener>>> {
        let listener = Box::pin(ModelChangeListenerContainer::<Listener>::default());
        model
            .model_tracker()
            .attach_peer(listener.as_ref().model_peer());
        listener
    }

    #[test]
    fn equal_rows_emit_no_events() {
        let model = VecModel::from(vec![1, 2, 3]);
        let listener = observe(&model);

        sync_rows(&model, vec![1, 2, 3]);

        assert!(listener.events.borrow().is_empty());
    }

    #[test]
    fn changing_one_row_emits_only_its_change() {
        let model = VecModel::from(vec![1, 2, 3]);
        let listener = observe(&model);

        sync_rows(&model, vec![1, 4, 3]);

        assert_eq!(*listener.events.borrow(), [Event::Changed(1)]);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 4, 3]);
    }

    #[test]
    fn growing_and_shrinking_only_notify_about_the_tail() {
        let model = VecModel::from(vec![1, 2]);
        let listener = observe(&model);

        sync_rows(&model, vec![1, 2, 3, 4]);

        assert_eq!(
            listener.events.take(),
            [Event::Added(2, 1), Event::Added(3, 1)]
        );
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 2, 3, 4]);

        sync_rows(&model, vec![1, 2]);

        assert_eq!(
            listener.events.take(),
            [Event::Removed(3, 1), Event::Removed(2, 1)]
        );
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 2]);
    }
}

#[cfg(test)]
mod monitor_tests {
    use wlr_control::protocol::{
        FrameSource, FrameStats, OutputInfo, OutputStatus, Problem, ProblemCode, Transform,
    };

    use super::*;

    #[test]
    fn equal_desktop_notice_codes_preserve_monitor_row_equality() {
        let monitor = |codes: Vec<i32>| MonitorData {
            name: "DP-1".into(),
            desktop: DesktopInfo {
                present: true,
                notices: ModelRc::new(VecModel::from(codes)),
                ..DesktopInfo::default()
            },
            ..MonitorData::default()
        };
        let model = VecModel::from(vec![monitor(vec![1, 2])]);

        let mut same = monitor(vec![1, 2]);
        reuse_desktop_notices(&model, 0, &mut same);
        assert!(model.row_data(0).as_ref() == Some(&same));

        let mut changed = monitor(vec![2, 1]);
        reuse_desktop_notices(&model, 0, &mut changed);
        assert_eq!(changed.desktop.notices.iter().collect::<Vec<_>>(), [2, 1]);
        assert!(model.row_data(0).as_ref() != Some(&changed));
    }

    #[test]
    fn monitor_uses_status_refresh_over_the_cached_output_list() {
        let mut view = OutputView {
            name: "DP-1".into(),
            info: Some(OutputInfo {
                name: "DP-1".into(),
                description: None,
                make: None,
                model: None,
                logical: None,
                physical: None,
                scale: 1.0,
                refresh_mhz: Some(120_000),
                transform: Transform::Normal,
            }),
            status: Some(OutputStatus {
                refresh_mhz: Some(60_000),
                ..OutputStatus::default()
            }),
        };
        assert_eq!(monitor_refresh_mhz(&view), Some(60_000));
        view.status.as_mut().unwrap().refresh_mhz = None;
        assert_eq!(monitor_refresh_mhz(&view), Some(120_000));
    }

    #[test]
    fn monitor_map_data_has_measured_fps_when_reported() {
        let mut view = OutputView {
            name: "DP-1".into(),
            info: None,
            status: Some(OutputStatus {
                stage: Stage::Active,
                connected: true,
                applied_hz: Some(120.0),
                frames: Some(FrameStats {
                    fps: 82.0,
                    discarded_fps: None,
                    source: FrameSource::Presentation,
                }),
                ..OutputStatus::default()
            }),
        };
        let map_data = |view: &OutputView| {
            monitor(
                view,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                },
                MonitorMarks {
                    selected: false,
                    rejected: None,
                    needs_browser: false,
                    color: 0,
                },
                None,
            )
        };
        let row = map_data(&view);
        assert_eq!(row.fps.as_str(), "82 of 120 fps");
        assert_eq!(row.fps_short.as_str(), "82");
        assert!(row.fps_below);
        assert_eq!(
            row.fps_description.as_str(),
            "Shown 82 frames/s · below target (120 frames/s)"
        );

        view.status.as_mut().unwrap().frames = None;
        let row = map_data(&view);
        assert_eq!(row.fps.as_str(), "");
        assert_eq!(row.fps_short.as_str(), "");
        assert!(!row.fps_below);
        assert_eq!(row.fps_description.as_str(), "");
    }

    #[test]
    fn active_monitor_has_an_audio_warning_even_without_a_diagnostic() {
        for message in [None, Some("audio worker stopped")] {
            let view = OutputView {
                name: "DP-1".into(),
                info: None,
                status: Some(OutputStatus {
                    stage: Stage::Active,
                    last_failure: Some(Problem {
                        code: ProblemCode::AudioDisabledAfterFailures,
                        message: message.map(str::to_owned),
                    }),
                    ..OutputStatus::default()
                }),
            };
            let row = monitor(
                &view,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                },
                MonitorMarks {
                    selected: true,
                    rejected: None,
                    needs_browser: false,
                    color: 0,
                },
                None,
            );
            assert_eq!(row.error_key, ErrorKey::AudioDisabled.index());
            assert_eq!(row.error.as_str(), message.unwrap_or_default());
        }
    }

    #[test]
    fn a_saved_web_wallpaper_without_the_browser_package_says_so() {
        let view = OutputView {
            name: "DP-1".into(),
            info: None,
            status: Some(OutputStatus {
                stage: Stage::Failed,
                last_failure: Some(Problem {
                    code: ProblemCode::RestoreFailed,
                    message: None,
                }),
                ..OutputStatus::default()
            }),
        };
        for (needs_browser, key) in [
            (true, ErrorKey::BrowserPackageMissing),
            (false, ErrorKey::RestoreFailed),
        ] {
            let row = monitor(
                &view,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                },
                MonitorMarks {
                    selected: true,
                    rejected: None,
                    needs_browser,
                    color: 0,
                },
                None,
            );
            assert_eq!(row.error_key, key.index());
        }
    }
}

#[cfg(test)]
#[path = "view_power_tests.rs"]
mod power_tests;

/// Power effect code (-1 unknown, 0 run, 1 cap, 2 pause), cap and first reason code
/// (0 none, 1 manual, 2 fullscreen, 3 occluded, 4 idle, 5 locked, 6 battery, 7 other).
pub fn power_codes(state: Option<&PowerState>) -> (i32, i32, i32) {
    let Some(state) = state else {
        return (-1, 0, 0);
    };
    let effect = match state.effect {
        PowerEffect::Run => 0,
        PowerEffect::Cap => 1,
        PowerEffect::Pause => 2,
    };
    let reason = state
        .reasons
        .first()
        .map_or(0, |reason| match reason.as_str() {
            "manual" => 1,
            "fullscreen" => 2,
            "occluded" => 3,
            "idle" => 4,
            "locked" => 5,
            "battery" => 6,
            _ => 7,
        });
    let cap = state.cap.and_then(|c| i32::try_from(c).ok()).unwrap_or(0);
    (effect, cap, reason)
}
