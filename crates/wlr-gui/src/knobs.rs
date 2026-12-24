//! Sliders of the monitors page: frame rate, speed of effects, and the
//! two power limits for checked monitors. A release or key sends one request.
//!
//! Gestures, grouping and snapping are [`crate::multi_knob`]; this module
//! adds the monitor colours, what each row reads from a monitor's settings,
//! the texts (tooltip, accessible label) and the request: one change
//! over the monitors a change touched, each over its own settings as the panel
//! was filled, which says what is news (the save of the panel,
//! [`settings_command`]). Decision `gui/multi-knob-slider`, section «UI».

use std::collections::BTreeMap;

use wlr_control::protocol::{Assignment, FPS_RANGE, FpsMode, PowerPolicy, Status};

use crate::{
    assign::{self, AssignError, Settings},
    change::Edit,
    limits::REDUCE_SLIDER_MAX,
    model,
    multi_knob::{
        Change, Face, Hit, Key, KeyOutcome, KnobView, MonitorInput, MultiKnob, Scale, Track,
        hit_test, refresh_divisors,
    },
    playback,
    precondition::{Bases, Form},
    tr,
};

/// Colours of the monitor palette (`Theme.monitor-color` in `ui/theme.slint`).
pub const PALETTE: usize = 5;

/// Knob radius in logical pixels (a 26 px knob).
pub const KNOB_RADIUS: f64 = 13.0;

/// A dragged knob closer than this to another one merges into it.
const SNAP_PX: f64 = 8.0;

/// Pointer travel below this is a click.
const CLICK_SLOP_PX: f64 = 3.0;

/// Refresh rate assumed while the manager reports none (as `model`).
const FALLBACK_REFRESH_HZ: u32 = 60;

/// The four numeric rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    FrameRate,
    /// Speed of effects (`playback_rate`).
    Rate,
    /// The cap of the `reduce` policy while windows cover the monitor.
    Occluded,
    /// The cap of the `reduce` policy while a fullscreen window covers the monitor.
    Fullscreen,
}

impl Kind {
    pub const ALL: [Self; 4] = [
        Self::FrameRate,
        Self::Rate,
        Self::Occluded,
        Self::Fullscreen,
    ];

    /// Its place in [`Self::ALL`] (the row index the window uses).
    pub fn index(self) -> usize {
        match self {
            Self::FrameRate => 0,
            Self::Rate => 1,
            Self::Occluded => 2,
            Self::Fullscreen => 3,
        }
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    /// The scale of the row; `None` for a speed the wallpapers do not offer.
    pub fn scale(self, ranges: &Ranges) -> Option<Scale> {
        let span = |(min, max): (u32, u32), big_step| Scale {
            min: f64::from(min),
            max: f64::from(max.max(min)),
            step: 1.0,
            big_step,
        };
        Some(match self {
            Self::FrameRate => Scale {
                min: ranges.fps.0,
                max: ranges.fps.1,
                step: 1.0,
                big_step: 10.0,
            },
            Self::Occluded | Self::Fullscreen => span(ranges.reduce, 5.0),
            Self::Rate => {
                let range = ranges.rate?;
                Scale {
                    min: f64::from(range.min) / 100.0,
                    max: f64::from(range.max) / 100.0,
                    step: f64::from(range.step) / 100.0,
                    big_step: 0.25,
                }
            }
        })
    }

    /// The row's name, the start of each knob's accessible label.
    pub fn label(self) -> &'static str {
        match self {
            Self::FrameRate => tr!("Frame rate"),
            Self::Rate => tr!("Speed of effects"),
            Self::Occluded => tr!("Covered by windows"),
            Self::Fullscreen => tr!("Fullscreen window"),
        }
    }

    /// A value with its unit: «60 fps» or «1.5×».
    pub fn value_text(self, value: f64) -> String {
        match self {
            Self::FrameRate | Self::Occluded | Self::Fullscreen => tr!("{} fps", short(value, 1)),
            Self::Rate => tr!("{}×", short(value, 2)),
        }
    }

    fn value(self, source: &Source) -> f64 {
        let s = &source.settings;
        match self {
            Self::FrameRate => match s.fps_mode {
                FpsMode::RefreshDivisor => source.refresh_hz() / f64::from(s.divisor.clamp(1, 8)),
                _ => f64::from(s.fps),
            },
            Self::Rate => f64::from(source.rate) / 100.0,
            Self::Occluded => f64::from(
                s.occluded
                    .reduce_fps()
                    .unwrap_or(PowerPolicy::DEFAULT_REDUCE_FPS),
            ),
            Self::Fullscreen => f64::from(
                s.fullscreen
                    .reduce_fps()
                    .unwrap_or(PowerPolicy::DEFAULT_REDUCE_FPS),
            ),
        }
    }

    /// Points of a monitor: the divisors of its refresh in `refresh-divisor`.
    fn points(self, source: &Source) -> Option<Vec<f64>> {
        (self == Self::FrameRate && source.settings.fps_mode == FpsMode::RefreshDivisor)
            .then(|| refresh_divisors(source.refresh_hz()))
    }

    /// `settings` with this row's field at `value`.
    fn write(self, source: &Source, value: f64) -> Settings {
        let mut s = source.settings.clone();
        let rounded = value.round().max(0.0) as u32;
        match self {
            Self::FrameRate => {
                if s.fps_mode == FpsMode::RefreshDivisor {
                    let n = (source.refresh_hz() / value.max(f64::MIN_POSITIVE)).round();
                    s.divisor = n.clamp(1.0, 8.0) as u8;
                } else {
                    s.fps_mode = FpsMode::Cap;
                    s.fps = rounded.clamp(*FPS_RANGE.start(), *FPS_RANGE.end());
                }
            }
            Self::Occluded => s.occluded = PowerPolicy::reduce(rounded.max(1)),
            Self::Fullscreen => s.fullscreen = PowerPolicy::reduce(rounded.max(1)),
            Self::Rate => {}
        }
        s
    }
}

/// Ranges of the rows that depend on limits and the wallpapers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranges {
    pub fps: (f64, f64),
    pub reduce: (u32, u32),
    /// Speeds every checked wallpaper accepts; `None` hides the row.
    pub rate: Option<playback::Range>,
}

impl Default for Ranges {
    fn default() -> Self {
        Self {
            fps: (f64::from(*FPS_RANGE.start()), f64::from(*FPS_RANGE.end())),
            reduce: (*FPS_RANGE.start(), REDUCE_SLIDER_MAX),
            rate: playback::Range::from_wire(0.25, 4.0, 0.01),
        }
    }
}

/// One checked monitor with a wallpaper, as the rows read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub name: String,
    /// Its settings as the panel was filled (`Form::own`).
    pub settings: Settings,
    pub refresh_mhz: Option<u32>,
    /// Speed of effects in hundredths.
    pub rate: u16,
}

impl Source {
    fn known_refresh_hz(&self) -> Option<f64> {
        self.refresh_mhz
            .filter(|mhz| *mhz > 0)
            .map(|mhz| f64::from(mhz) / 1000.0)
    }

    fn refresh_hz(&self) -> f64 {
        self.known_refresh_hz()
            .unwrap_or(f64::from(FALLBACK_REFRESH_HZ))
    }

    fn frame_rate(&self) -> FrameRate {
        match self.settings.fps_mode {
            FpsMode::RefreshDivisor => FrameRate::Divisor(self.refresh_hz()),
            FpsMode::Cap => FrameRate::Cap(self.refresh_mhz),
        }
    }
}

/// End the slider at the highest exact refresh among the checked monitors.
/// Only cap sources are bounded by the protocol cap (decision
/// `gui/frame-rate-slider-ends-at-refresh`). Unknown refresh uses 60 Hz in
/// divisor mode and the protocol cap in cap mode.
#[must_use]
pub fn fps_range(sources: &[Source]) -> (f64, f64) {
    let limit = f64::from(*FPS_RANGE.end());
    let max = sources
        .iter()
        .map(|source| match source.settings.fps_mode {
            FpsMode::RefreshDivisor => source.refresh_hz(),
            FpsMode::Cap => source.known_refresh_hz().unwrap_or(limit).min(limit),
        })
        .reduce(f64::max)
        .unwrap_or(limit);
    (f64::from(*FPS_RANGE.start()), max)
}

#[derive(Clone, Copy, Debug)]
enum FrameRate {
    Divisor(f64),
    Cap(Option<u32>),
}

impl FrameRate {
    fn at_refresh(self, value: f64) -> bool {
        match self {
            // The last divisor point (÷1) is the refresh itself.
            Self::Divisor(refresh_hz) => value == refresh_hz,
            Self::Cap(refresh_mhz) => model::cap_at_refresh(value.round() as u32, refresh_mhz),
        }
    }
}

/// The sources of the monitors `form` was filled with.
pub fn sources_of(
    form: &Form,
    refresh_mhz: impl Fn(&str) -> Option<u32>,
    rate: impl Fn(&str) -> u16,
) -> Vec<Source> {
    form.own()
        .iter()
        .map(|(name, settings)| Source {
            name: name.clone(),
            settings: settings.clone(),
            refresh_mhz: refresh_mhz(name),
            rate: rate(name),
        })
        .collect()
}

/// The palette index of every monitor: its place among all known monitors
/// in name order (case-insensitive), modulo [`PALETTE`]. It does not depend
/// on which monitors are checked, so a colour stays while checks change.
pub fn colors<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut sorted: Vec<&str> = names.into_iter().collect();
    sorted.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    sorted.dedup();
    sorted
        .into_iter()
        .enumerate()
        .map(|(i, name)| (name.to_owned(), i % PALETTE))
        .collect()
}

/// The knob model's input for row `kind`.
pub fn inputs(
    kind: Kind,
    sources: &[Source],
    colors: &BTreeMap<String, usize>,
) -> Vec<MonitorInput> {
    sources
        .iter()
        .map(|s| MonitorInput {
            name: s.name.clone(),
            value: kind.value(s),
            color: colors.get(&s.name).copied().unwrap_or(0),
            points: kind.points(s),
        })
        .collect()
}

/// The settings `changes` write, per changed monitor (`Rate` writes none:
/// the speed is not a panel setting).
pub fn edits(kind: Kind, changes: &[Change], sources: &[Source]) -> Vec<(String, Settings)> {
    if kind == Kind::Rate {
        return Vec::new();
    }
    changes
        .iter()
        .filter_map(|c| {
            let source = sources.iter().find(|s| s.name == c.monitor)?;
            Some((c.monitor.clone(), kind.write(source, c.value)))
        })
        .collect()
}

fn fps_preset_limit(sources: &[Source]) -> Option<f64> {
    (!sources.is_empty() && sources.iter().all(|s| s.settings.fps_mode == FpsMode::Cap))
        .then(|| fps_range(sources).1)
}

/// The cap presets within the current frame-rate scale.
pub fn fps_presets(sources: &[Source]) -> impl Iterator<Item = i32> {
    let max = fps_preset_limit(sources);
    [24, 30, 60, 120, 144]
        .into_iter()
        .filter(move |&preset| max.is_some_and(|max| f64::from(preset) <= max))
}

/// Applies a cap preset to only the monitors whose resulting settings differ.
pub fn fps_preset_changes(sources: &[Source], value: f64) -> Vec<Change> {
    if !fps_preset_limit(sources).is_some_and(|max| {
        (f64::from(*FPS_RANGE.start())..=max).contains(&value) && value.round() <= max
    }) {
        return Vec::new();
    }
    let changes: Vec<Change> = sources
        .iter()
        .map(|source| Change {
            monitor: source.name.clone(),
            value,
        })
        .collect();
    edits(Kind::FrameRate, &changes, sources)
        .into_iter()
        .filter_map(|(monitor, settings)| {
            let source = sources.iter().find(|source| source.name == monitor)?;
            (settings != source.settings).then_some(Change { monitor, value })
        })
        .collect()
}

/// «In step with the monitor» switched for several monitors: each one not
/// yet in that mode moves to it over its own refresh — on, the divisor nearest
/// to its cap; off, the cap `refresh / n` (as the switch of one monitor).
pub fn multiple_edits(sources: &[Source], on: bool) -> Vec<(String, Settings)> {
    sources
        .iter()
        .filter(|s| (s.settings.fps_mode == FpsMode::RefreshDivisor) != on)
        .map(|s| {
            let mut settings = s.settings.clone();
            if on {
                let divisor = crate::model::divisor_for(settings.fps, s.refresh_mhz);
                settings.fps_mode = FpsMode::RefreshDivisor;
                settings.divisor = u8::try_from(divisor).unwrap_or(1);
            } else {
                settings.fps = crate::model::fps_for(u32::from(settings.divisor), s.refresh_mhz);
                settings.fps_mode = FpsMode::Cap;
            }
            (s.name.clone(), settings)
        })
        .collect()
}

/// The one edit of `changes`: the changed monitors only, each over what the form
/// was filled with.
///
/// # Errors
///
/// [`AssignError`] when a monitor has no assignment or nothing changed.
pub fn command(
    kind: Kind,
    changes: &[Change],
    sources: &[Source],
    status: Option<&Status>,
    bases: Option<&Bases>,
) -> Result<Edit, AssignError> {
    if kind != Kind::Rate {
        return settings_command(status, &edits(kind, changes, sources), bases);
    }
    let rates = changes.iter().map(|change| {
        let rate = (change.value * 100.0).round().clamp(1.0, 65535.0) as u16;
        (change.monitor.as_str(), playback::field_of(rate))
    });
    edit(status, bases, rates, |assignment, rate| {
        assignment.playback_rate = rate;
    })
}

/// Writes panel settings over the form's base assignment for each output.
///
/// # Errors
///
/// [`AssignError`] when there is no assignment to change.
pub fn settings_command(
    status: Option<&Status>,
    edits: &[(String, Settings)],
    bases: Option<&Bases>,
) -> Result<Edit, AssignError> {
    let edits = edits
        .iter()
        .map(|(name, settings)| (name.as_str(), settings));
    edit(status, bases, edits, |assignment, settings| {
        settings.write_to(assignment);
    })
}

fn edit<'a, T>(
    status: Option<&Status>,
    bases: Option<&Bases>,
    values: impl Iterator<Item = (&'a str, T)>,
    write: impl Fn(&mut Assignment, T),
) -> Result<Edit, AssignError> {
    let mut wanted = Vec::new();
    for (output, value) in values {
        let mut assignment = settings_base(status, bases, output)?;
        write(&mut assignment, value);
        wanted.push(assignment);
    }
    if wanted.is_empty() {
        return Err(AssignError::NoOutputs);
    }
    Ok(Edit::settings(wanted, |output| {
        settings_base(status, bases, output).ok()
    }))
}

fn settings_base(
    status: Option<&Status>,
    bases: Option<&Bases>,
    output: &str,
) -> Result<Assignment, AssignError> {
    bases
        .and_then(|bases| bases.0.get(output))
        .cloned()
        .unwrap_or_else(|| assign::settings_base(status, output))
        .ok_or_else(|| AssignError::NoAssignment(output.to_owned()))
}

/// Per segment, the colours of the monitors whose value is that segment:
/// `values` are `(colour, segment)` in name order; a segment outside
/// `0..segments` is on none.
pub fn segment_dots(values: &[(usize, i32)], segments: usize) -> Vec<Vec<usize>> {
    let mut dots = vec![Vec::new(); segments];
    for &(color, segment) in values {
        if let Some(list) = usize::try_from(segment).ok().and_then(|s| dots.get_mut(s)) {
            list.push(color);
        }
    }
    dots
}

/// «HDMI-A-1, DP-1», from four on «A, B, C and 2 more».
pub fn names_text(names: &[String]) -> String {
    if names.len() <= 3 {
        return names.join(", ");
    }
    tr!("{} and {} more", names[..3].join(", "), names.len() - 3)
}

/// What the pointer is over on a knob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverPart {
    None,
    Center,
    Sector(usize),
}

/// One knob ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct KnobDraw {
    pub view: KnobView,
    /// Centre on the track as a share of its width, `0..=1`.
    pub t: f64,
    pub hover: HoverPart,
    /// Accessible label: the row name, plus monitor names in a multi-monitor row.
    pub label: String,
    /// Accessible value: the value with its unit.
    pub value: String,
}

/// One row ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct RowView {
    pub knobs: Vec<KnobDraw>,
    /// The monitors have different values.
    pub mixed: bool,
    /// The value with its unit when all are equal, else empty.
    pub value_text: String,
    /// «HDMI-A-1: 60 fps · DP-1: 30 fps» when mixed, else empty.
    pub values_line: String,
    /// The tooltip and where it points (share of the width).
    pub tooltip: Option<(String, f64)>,
    /// A dragged knob's way from where it was (shares of the width): dashed.
    pub path: Option<(f64, f64)>,
    /// Releasing now merges: the tooltip says so.
    pub snap: bool,
    /// The counter's list «Detach DP-1»: name and colour.
    pub list: Vec<(String, usize)>,
}

/// One numeric row: the knob model plus hover and the counter's list.
#[derive(Clone, Debug)]
pub struct Row {
    kind: Kind,
    scale: Scale,
    width: f64,
    knob: MultiKnob,
    frame_rates: BTreeMap<String, FrameRate>,
    /// Names of the hovered knob and the part under the pointer.
    hover: Option<(Vec<String>, Hit)>,
    /// The counter list is open for the knob of these monitors.
    list: Option<Vec<String>>,
}

impl Row {
    pub fn new(
        kind: Kind,
        scale: Scale,
        width: f64,
        sources: &[Source],
        colors: &BTreeMap<String, usize>,
    ) -> Self {
        let knob = Self::model(kind, &scale, width, inputs(kind, sources, colors));
        Self {
            kind,
            scale,
            width,
            knob,
            frame_rates: Self::frame_rates(kind, sources),
            hover: None,
            list: None,
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Fresh values (a status, a refill); keeps selection and drag by name
    /// while the scale stays the same.
    pub fn update(&mut self, scale: Scale, sources: &[Source], colors: &BTreeMap<String, usize>) {
        let inputs = inputs(self.kind, sources, colors);
        self.frame_rates = Self::frame_rates(self.kind, sources);
        if scale != self.scale {
            self.knob = Self::model(self.kind, &scale, self.width, inputs);
            self.scale = scale;
        } else {
            self.knob.update_monitors(inputs);
        }
    }

    fn model(kind: Kind, scale: &Scale, width: f64, inputs: Vec<MonitorInput>) -> MultiKnob {
        let knob = MultiKnob::new(scale.clone(), track(width), inputs);
        if kind == Kind::FrameRate {
            // Caps are whole FPS; a divisor can reach the exact fractional end.
            return knob.with_continuous_end(scale.max.floor().min(f64::from(*FPS_RANGE.end())));
        }
        knob
    }

    fn frame_rates(kind: Kind, sources: &[Source]) -> BTreeMap<String, FrameRate> {
        if kind != Kind::FrameRate {
            return BTreeMap::new();
        }
        sources
            .iter()
            .map(|source| (source.name.clone(), source.frame_rate()))
            .collect()
    }

    /// The track got a new width (logical px).
    pub fn set_width(&mut self, width: f64) {
        if width > 0.0 && (width - self.width).abs() > 0.01 {
            self.width = width;
            self.knob.set_track(track(width));
        }
    }

    /// Pointer down at track `(x, y)` (y from the centre line).
    pub fn press(&mut self, x: f64, y: f64) -> bool {
        self.list = None;
        self.knob.press(x, y, KNOB_RADIUS).is_some()
    }

    pub fn move_to(&mut self, x: f64) {
        self.knob.move_to(x);
    }

    /// Pointer up: a drag commits, a click selects (a counter opens its list).
    pub fn release(&mut self) -> Option<Vec<Change>> {
        let dragged = self.knob.is_dragging();
        let changes = self.knob.release();
        if !dragged {
            self.list = self
                .knob
                .knobs()
                .into_iter()
                .find(|k| k.selected && matches!(k.face, Face::Counter(_)))
                .map(|k| k.names);
        }
        changes
    }

    pub fn cancel(&mut self) -> bool {
        self.knob.cancel()
    }

    /// Keyboard; Esc also closes the counter's list first.
    pub fn key(&mut self, key: Key, shift: bool) -> KeyOutcome {
        if key == Key::Escape && self.list.take().is_some() {
            return KeyOutcome {
                handled: true,
                command: None,
            };
        }
        self.knob.key(key, shift)
    }

    /// Accessible increment/decrement of knob `index` (value order).
    pub fn step_knob(&mut self, index: usize, up: bool, big: bool) -> Option<Vec<Change>> {
        if !self.knob.select_knob(index) {
            return None;
        }
        let key = if up { Key::Right } else { Key::Left };
        self.knob.key(key, big).command
    }

    /// Pointer over the track at `(x, y)`.
    pub fn hover(&mut self, x: f64, y: f64) {
        self.hover = self
            .knob
            .knobs()
            .into_iter()
            .filter_map(|k| {
                let dx = x - k.x;
                let hit = hit_test(dx, y, KNOB_RADIUS, k.names.len())?;
                Some((dx.hypot(y), k.names, hit))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, names, hit)| (names, hit));
    }

    pub fn leave(&mut self) {
        self.hover = None;
    }

    /// «Detach DP-1» in the counter's list: arrows then move only it.
    pub fn pick(&mut self, name: &str) -> bool {
        self.list = None;
        self.knob.select_monitor(name)
    }

    pub fn monitor_value(&self, name: &str) -> Option<f64> {
        self.knob.monitor_value(name)
    }

    pub fn view(&self) -> RowView {
        let kind = self.kind;
        let mut views = self.knob.knobs();
        if let [only] = views.as_mut_slice()
            && only.names.len() == 1
        {
            only.face = Face::Simple;
            only.labels.clear();
        }
        let mixed = views.len() > 1;
        let value_text = |k: &KnobView, merging: Option<&KnobView>| {
            let at_refresh = kind == Kind::FrameRate
                && k.names
                    .iter()
                    .chain(merging.into_iter().flat_map(|other| &other.names))
                    .all(|name| {
                        self.frame_rates
                            .get(name)
                            .is_some_and(|rate| rate.at_refresh(k.value))
                    });
            if at_refresh {
                tr!("as fast as the monitor").to_owned()
            } else {
                kind.value_text(k.value)
            }
        };
        let tip = |k: &KnobView| {
            let value = value_text(k, None);
            if k.face == Face::Simple {
                value
            } else {
                format!("{} · {value}", names_text(&k.names))
            }
        };
        let mut tooltip = None;
        let mut path = None;
        let mut snap = false;
        if let Some(dragged) = views.iter().find(|k| k.dragging) {
            if let Some(target) = views.iter().find(|k| k.snap_target) {
                snap = true;
                tooltip = Some((
                    tr!("Release to merge · {}", value_text(target, Some(dragged))),
                    target.t,
                ));
            } else {
                tooltip = Some((tip(dragged), dragged.t));
            }
            let from = dragged
                .names
                .first()
                .and_then(|n| self.knob.monitor_position(n));
            path = from
                .filter(|f| (f - dragged.t).abs() > 1e-6)
                .map(|f| (f, dragged.t));
        } else if let Some((names, _)) = &self.hover
            && let Some(k) = views.iter().find(|k| &k.names == names)
        {
            tooltip = Some((tip(k), k.t));
        }
        let values_line = if mixed {
            let mut all: Vec<_> = views
                .iter()
                .flat_map(|k| k.names.iter().map(move |n| (n, k)))
                .collect();
            all.sort_by_key(|(name, _)| name.to_lowercase());
            all.iter()
                .map(|(n, k)| format!("{n}: {}", value_text(k, None)))
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            String::new()
        };
        let list = self
            .list
            .as_ref()
            .and_then(|names| views.iter().find(|k| &k.names == names))
            .map(|k| {
                k.names
                    .iter()
                    .cloned()
                    .zip(k.colors.iter().copied())
                    .collect()
            })
            .unwrap_or_default();
        let row_value = match views.as_slice() {
            [one] => value_text(one, None),
            _ => String::new(),
        };
        let knobs = views
            .into_iter()
            .map(|view| {
                let hover = match &self.hover {
                    Some((names, hit)) if !view.dragging && names == &view.names => {
                        match (view.face, hit) {
                            (Face::Simple, _) | (_, Hit::Center) => HoverPart::Center,
                            (_, Hit::Sector(i)) => HoverPart::Sector(*i),
                        }
                    }
                    _ => HoverPart::None,
                };
                KnobDraw {
                    t: view.t,
                    hover,
                    label: if view.face == Face::Simple {
                        kind.label().to_owned()
                    } else {
                        tr!("{}: {}", kind.label(), view.names.join(", "))
                    },
                    value: value_text(&view, None),
                    view,
                }
            })
            .collect();
        RowView {
            knobs,
            mixed,
            value_text: row_value,
            values_line,
            tooltip,
            path,
            snap,
            list,
        }
    }
}

fn track(width: f64) -> Track {
    Track {
        width_px: width,
        snap_px: SNAP_PX,
        click_slop_px: CLICK_SLOP_PX,
    }
}

/// `value` with at most `decimals` decimals, no trailing zeros.
fn short(value: f64, decimals: usize) -> String {
    let s = format!("{value:.decimals$}");
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    };
    if s == "-0" { "0".to_owned() } else { s }
}

#[cfg(test)]
mod tests;
