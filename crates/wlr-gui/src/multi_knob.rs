//! Composite slider for several monitors: the pure model behind one slider row
//! when the user has checked more than one monitor.
//!
//! Monitors with equal values (and, in points mode, the same point set) share one
//! knob; different values get a knob each, so "mixed" is simply "more than one
//! knob". A knob shared by two to [`SECTOR_LIMIT`] monitors uses pie sectors in
//! name order, a bigger one uses a counter. On a knob with multiple sectors, the
//! pointer can grab the centre to move the whole knob or grab a sector to detach
//! its monitor. Single-monitor and counter knobs move as a whole.
//! Dragging only previews; the [`Change`] list is produced on release, and Esc
//! cancels. Keyboard changes produce changes at once.
//!
//! No toolkit and no protocol here: positions are track pixels (x from the track
//! start, y from the track centre line, y down), values are `f64` in scale units,
//! and the caller turns [`Change`]s into requests and words into `@tr` text.
//! Decision `gui/multi-knob-slider`.

use std::cmp::Ordering;
use std::f64::consts::TAU;

/// Most monitors a knob draws as sectors; from `SECTOR_LIMIT + 1` it shows a counter.
pub const SECTOR_LIMIT: usize = 3;

/// The central grip radius as a share of the radius of a knob with multiple sectors.
pub const CENTER_RATIO: f64 = 0.42;

/// Value range of a continuous slider. In points mode `step` is unused and
/// `big_step` is the distance (in value units) a Shift+arrow aims for.
#[derive(Clone, Debug, PartialEq)]
pub struct Scale {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub big_step: f64,
}

/// Track geometry in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Track {
    /// Pixel distance from `Scale::min` to `Scale::max`.
    pub width_px: f64,
    /// A dragged knob closer than this to another compatible knob merges into it.
    pub snap_px: f64,
    /// Pointer travel below this is a click (select), not a drag.
    pub click_slop_px: f64,
}

/// One checked monitor as the caller knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInput {
    pub name: String,
    pub value: f64,
    /// Index into the caller's monitor palette.
    pub color: usize,
    /// Allowed values ("multiple of the refresh rate"); `None` is the continuous scale.
    pub points: Option<Vec<f64>>,
}

/// One monitor's new value: the release or key command is a list of these.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub monitor: String,
    pub value: f64,
}

/// How a knob is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// A plain accent knob for a row with a single monitor.
    Simple,
    /// Equal sectors, one per monitor, clockwise from 12 o'clock in name order.
    Sectors(usize),
    /// A number: too many monitors for readable sectors.
    Counter(usize),
}

/// What a press inside a knob grabbed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The whole knob.
    Center,
    /// Sector `i` of the knob, i.e. its `i`-th monitor in name order.
    Sector(usize),
}

/// Keys the slider handles. Shift is passed separately; Shift+Tab is `BackTab`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Left,
    Right,
    Tab,
    BackTab,
    Escape,
}

/// Result of [`MultiKnob::key`]: `handled == false` lets the key go on (Tab past
/// the last knob moves focus out of the slider).
#[derive(Clone, Debug, PartialEq)]
pub struct KeyOutcome {
    pub handled: bool,
    pub command: Option<Vec<Change>>,
}

/// One knob ready to draw; the lists are parallel and in name order.
#[derive(Clone, Debug, PartialEq)]
pub struct KnobView {
    pub value: f64,
    /// Fraction of the track, `0..=1`.
    pub t: f64,
    /// Centre on the track, `0..=Track::width_px`.
    pub x: f64,
    pub names: Vec<String>,
    /// Short labels under the knob (`H1`, `DP1`, `E1`), see [`short_labels`].
    pub labels: Vec<String>,
    pub colors: Vec<usize>,
    pub face: Face,
    pub selected: bool,
    /// The knob follows the pointer (preview value).
    pub dragging: bool,
    /// Releasing now merges the dragged knob into this one: highlight it.
    pub snap_target: bool,
    /// The value with at most two decimals, `.` as separator; unit and locale are the UI's.
    pub value_text: String,
}

#[derive(Clone, Debug)]
struct Monitor {
    name: String,
    value: f64,
    color: usize,
    /// Index into `MultiKnob::classes`: monitors of one class share a point set.
    class: usize,
    label: String,
}

#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: usize,
    /// Only the anchor monitor moves (picked from the list), not its whole knob.
    solo: bool,
}

#[derive(Clone, Debug)]
struct Press {
    /// Monitors of the pressed knob (a click selects them).
    knob: Vec<usize>,
    /// Monitors that move when the press becomes a drag.
    moving: Vec<usize>,
    start_x: f64,
    /// Pointer x minus knob centre at press time.
    offset: f64,
    dragging: bool,
    preview: f64,
    /// Members of the static knob the drag would merge into.
    target: Option<Vec<usize>>,
}

#[derive(Clone, Debug)]
struct Group {
    value: f64,
    class: usize,
    members: Vec<usize>,
    moving: bool,
}

/// The composite slider state.
#[derive(Clone, Debug)]
pub struct MultiKnob {
    scale: Scale,
    /// Limit for continuous values when it is set independently of the scale end.
    continuous_end: Option<f64>,
    track: Track,
    /// In name order (case-insensitive, then exact).
    monitors: Vec<Monitor>,
    /// Distinct point sets; `None` is the continuous scale.
    classes: Vec<Option<Vec<f64>>>,
    selection: Option<Selection>,
    press: Option<Press>,
}

impl MultiKnob {
    pub fn new(scale: Scale, track: Track, monitors: Vec<MonitorInput>) -> Self {
        let mut knob = Self {
            scale,
            continuous_end: None,
            track,
            monitors: Vec::new(),
            classes: Vec::new(),
            selection: None,
            press: None,
        };
        knob.load(monitors);
        knob
    }

    /// Limit continuous edits to an attainable endpoint without restricting point sets.
    pub(super) fn with_continuous_end(mut self, end: f64) -> Self {
        self.continuous_end = Some(end);
        self
    }

    /// New track geometry (the row was resized).
    pub fn set_track(&mut self, track: Track) {
        self.track = track;
    }

    /// Fresh values from the manager. Keeps the selection and a running drag by
    /// monitor name; a drag whose monitors are gone is dropped.
    pub fn update_monitors(&mut self, monitors: Vec<MonitorInput>) {
        let old = std::mem::take(&mut self.monitors);
        let (selection, press) = (self.selection.take(), self.press.take());
        self.load(monitors);
        let remap = |i: usize| self.index_of(&old[i].name);
        let remap_all = |list: &[usize]| list.iter().map(|&i| remap(i)).collect::<Option<Vec<_>>>();
        let selection = selection.and_then(|s| {
            remap(s.anchor).map(|anchor| Selection {
                anchor,
                solo: s.solo,
            })
        });
        let press = press.and_then(|p| {
            let knob = remap_all(&p.knob)?;
            let moving = remap_all(&p.moving)?;
            // The moving monitors must still share one point set to move as one.
            let one_class = moving
                .windows(2)
                .all(|w| self.monitors[w[0]].class == self.monitors[w[1]].class);
            let class = self.monitors[moving[0]].class;
            let preview = if p.dragging {
                self.allowed_value(p.preview, class)
            } else {
                p.preview
            };
            one_class.then_some(Press {
                knob,
                moving,
                preview,
                target: None,
                ..p
            })
        });
        self.selection = selection;
        self.press = press;
    }

    /// Knobs in value order; while dragging, the dragged monitors are one knob at
    /// the preview value.
    pub fn knobs(&self) -> Vec<KnobView> {
        let selected = self.selection.map(|s| s.anchor);
        let target = self.press.as_ref().and_then(|p| p.target.as_deref());
        self.groups()
            .into_iter()
            .map(|g| {
                let n = g.members.len();
                let field = |f: fn(&Monitor) -> String| -> Vec<String> {
                    g.members.iter().map(|&i| f(&self.monitors[i])).collect()
                };
                let t = self.value_to_t(g.value, g.class);
                KnobView {
                    value: g.value,
                    t,
                    x: t * self.track.width_px,
                    names: field(|m| m.name.clone()),
                    labels: field(|m| m.label.clone()),
                    colors: g.members.iter().map(|&i| self.monitors[i].color).collect(),
                    face: if n <= SECTOR_LIMIT {
                        Face::Sectors(n)
                    } else {
                        Face::Counter(n)
                    },
                    selected: selected.is_some_and(|a| g.members.contains(&a)),
                    dragging: g.moving,
                    snap_target: !g.moving && target == Some(g.members.as_slice()),
                    value_text: value_text(g.value),
                }
            })
            .collect()
    }

    /// The monitors have different values ("mixed" in the UI).
    pub fn mixed(&self) -> bool {
        self.groups().len() > 1
    }

    /// Committed value of a monitor (never the drag preview).
    pub fn monitor_value(&self, name: &str) -> Option<f64> {
        self.index_of(name).map(|i| self.monitors[i].value)
    }

    /// Position of a monitor's committed value as a fraction of the track.
    pub(super) fn monitor_position(&self, name: &str) -> Option<f64> {
        let monitor = &self.monitors[self.index_of(name)?];
        Some(self.value_to_t(monitor.value, monitor.class))
    }

    /// Pointer down at track position `(x, y)` with knob radius `r`. Returns what
    /// was hit, `None` when no knob is under the pointer.
    pub fn press(&mut self, x: f64, y: f64, r: f64) -> Option<Hit> {
        self.press = None;
        let groups = self.groups();
        let (group, hit) = groups
            .iter()
            .filter_map(|g| {
                let dx = x - self.value_to_x(g.value, g.class);
                let hit = hit_test(dx, y, r, g.members.len())?;
                Some((g, hit, dx.hypot(y)))
            })
            .min_by(|a, b| a.2.total_cmp(&b.2))
            .map(|(g, hit, _)| (g, hit))?;
        let moving = match hit {
            Hit::Center => group.members.clone(),
            Hit::Sector(i) => vec![group.members[i]],
        };
        self.start_press(group.members.clone(), moving, x, group.value);
        Some(hit)
    }

    /// Start dragging one monitor out of its knob (the counter's monitor list).
    pub fn press_monitor(&mut self, name: &str, x: f64) -> bool {
        let Some(m) = self.index_of(name) else {
            return false;
        };
        let knob = self
            .groups()
            .into_iter()
            .find(|g| g.members.contains(&m))
            .map(|g| g.members)
            .unwrap_or_else(|| vec![m]);
        self.start_press(knob, vec![m], x, self.monitors[m].value);
        true
    }

    /// Pointer moved to track x. Below the click slop nothing changes.
    pub fn move_to(&mut self, x: f64) {
        let Some(press) = self.press.as_ref() else {
            return;
        };
        if !press.dragging && (x - press.start_x).abs() < self.track.click_slop_px {
            return;
        }
        let moving = press.moving.clone();
        let centre = x - press.offset;
        let class = self.monitors[moving[0]].class;
        let mut preview = self.snap(self.x_to_value(centre), class);
        let target = self
            .static_groups(&moving)
            .into_iter()
            .filter(|g| g.class == class)
            .map(|g| ((centre - self.value_to_x(g.value, g.class)).abs(), g))
            .filter(|(d, _)| *d <= self.track.snap_px)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, g)| g);
        if let Some(g) = &target {
            preview = self.allowed_value(g.value, class);
        }
        if let Some(press) = self.press.as_mut() {
            press.dragging = true;
            press.preview = preview;
            // A bounded value only merges if it still equals the stored target.
            press.target = target
                .filter(|g| approx_eq(preview, g.value))
                .map(|g| g.members);
        }
    }

    /// Pointer up. A click selects the pressed knob; a drag commits the preview
    /// and returns the monitors whose value changed (`None` if none did).
    pub fn release(&mut self) -> Option<Vec<Change>> {
        let press = self.press.take()?;
        if !press.dragging {
            self.selection = Some(Selection {
                anchor: press.knob[0],
                solo: false,
            });
            return None;
        }
        self.selection = Some(Selection {
            anchor: press.moving[0],
            solo: false,
        });
        self.commit(&press.moving, press.preview)
    }

    /// Drop a press or drag without a command (Esc, pointer lost).
    pub fn cancel(&mut self) -> bool {
        self.press.take().is_some()
    }

    pub fn is_dragging(&self) -> bool {
        self.press.as_ref().is_some_and(|p| p.dragging)
    }

    /// Keyboard. Arrows step the selected knob (or the only knob), Shift takes
    /// the big step; Tab/BackTab walk knobs in value order; Escape cancels a drag
    /// or clears the selection.
    pub fn key(&mut self, key: Key, shift: bool) -> KeyOutcome {
        let unhandled = KeyOutcome {
            handled: false,
            command: None,
        };
        let handled = |command| KeyOutcome {
            handled: true,
            command,
        };
        match key {
            Key::Escape => {
                if self.cancel() || self.selection.take().is_some() {
                    handled(None)
                } else {
                    unhandled
                }
            }
            Key::Tab | Key::BackTab => {
                let groups = self.groups();
                let current = self
                    .selection
                    .and_then(|s| groups.iter().position(|g| g.members.contains(&s.anchor)));
                let next = match (key, current) {
                    (Key::Tab, None) => Some(0),
                    (Key::Tab, Some(i)) => Some(i + 1),
                    (_, None) => groups.len().checked_sub(1),
                    (_, Some(i)) => i.checked_sub(1),
                };
                match next.and_then(|i| groups.get(i)) {
                    Some(g) => {
                        self.selection = Some(Selection {
                            anchor: g.members[0],
                            solo: false,
                        });
                        handled(None)
                    }
                    None => unhandled,
                }
            }
            Key::Left | Key::Right => {
                if self.press.is_some() {
                    return handled(None);
                }
                let groups = self.groups();
                if self.selection.is_none()
                    && let [only] = groups.as_slice()
                {
                    self.selection = Some(Selection {
                        anchor: only.members[0],
                        solo: false,
                    });
                }
                let Some(sel) = self.selection else {
                    return unhandled;
                };
                let moving = if sel.solo {
                    vec![sel.anchor]
                } else {
                    groups
                        .into_iter()
                        .find(|g| g.members.contains(&sel.anchor))
                        .map(|g| g.members)
                        .unwrap_or_else(|| vec![sel.anchor])
                };
                let dir = if key == Key::Right { 1.0 } else { -1.0 };
                let anchor = &self.monitors[sel.anchor];
                let value = self.step(anchor.value, dir, shift, anchor.class);
                handled(self.commit(&moving, value))
            }
        }
    }

    /// Select one monitor alone (the counter's list): arrows then move only it.
    pub fn select_monitor(&mut self, name: &str) -> bool {
        let Some(anchor) = self.index_of(name) else {
            return false;
        };
        self.selection = Some(Selection { anchor, solo: true });
        true
    }

    /// Select knob `index` (value order, as [`Self::knobs`]): an accessible
    /// increment or decrement then steps it. `false` past the last knob.
    pub fn select_knob(&mut self, index: usize) -> bool {
        let Some(group) = self.groups().into_iter().nth(index) else {
            return false;
        };
        self.selection = Some(Selection {
            anchor: group.members[0],
            solo: false,
        });
        true
    }

    /// The monitor the selection is anchored to (the picked one in solo mode).
    pub fn selected_monitor(&self) -> Option<&str> {
        self.selection
            .map(|s| self.monitors[s.anchor].name.as_str())
    }

    fn load(&mut self, inputs: Vec<MonitorInput>) {
        let mut inputs = inputs;
        inputs.sort_by(|a, b| name_order(&a.name, &b.name));
        let labels = short_labels(&inputs.iter().map(|m| m.name.as_str()).collect::<Vec<_>>());
        self.classes.clear();
        self.monitors = inputs
            .into_iter()
            .zip(labels)
            .map(|(m, label)| {
                let points = m.points.map(normalize_points);
                let class = match self.classes.iter().position(|c| same_points(c, &points)) {
                    Some(c) => c,
                    None => {
                        self.classes.push(points);
                        self.classes.len() - 1
                    }
                };
                Monitor {
                    name: m.name,
                    value: m.value,
                    color: m.color,
                    class,
                    label,
                }
            })
            .collect();
    }

    fn index_of(&self, name: &str) -> Option<usize> {
        self.monitors.iter().position(|m| m.name == name)
    }

    fn start_press(&mut self, knob: Vec<usize>, moving: Vec<usize>, x: f64, value: f64) {
        let offset = x - self.value_to_x(value, self.monitors[moving[0]].class);
        self.press = Some(Press {
            knob,
            moving,
            start_x: x,
            offset,
            dragging: false,
            preview: value,
            target: None,
        });
    }

    fn commit(&mut self, moving: &[usize], value: f64) -> Option<Vec<Change>> {
        // A reported refresh below 1 Hz leaves no whole-FPS cap inside the scale.
        let class = self.monitors[moving[0]].class;
        if self.classes[class].is_none()
            && self.continuous_end.is_some_and(|end| end < self.scale.min)
        {
            return None;
        }
        let mut changes = Vec::new();
        for &i in moving {
            let monitor = &mut self.monitors[i];
            if !approx_eq(monitor.value, value) {
                monitor.value = value;
                changes.push(Change {
                    monitor: monitor.name.clone(),
                    value,
                });
            }
        }
        (!changes.is_empty()).then_some(changes)
    }

    /// Committed groups of the monitors not in `exclude`, in value order.
    fn static_groups(&self, exclude: &[usize]) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for (i, m) in self.monitors.iter().enumerate() {
            if exclude.contains(&i) {
                continue;
            }
            match groups
                .iter_mut()
                .find(|g| g.class == m.class && approx_eq(g.value, m.value))
            {
                Some(g) => g.members.push(i),
                None => groups.push(Group {
                    value: m.value,
                    class: m.class,
                    members: vec![i],
                    moving: false,
                }),
            }
        }
        sort_groups(&mut groups);
        groups
    }

    /// Groups as drawn: during a drag the moving monitors are their own group.
    fn groups(&self) -> Vec<Group> {
        match self.press.as_ref().filter(|p| p.dragging) {
            None => self.static_groups(&[]),
            Some(p) => {
                let mut groups = self.static_groups(&p.moving);
                groups.push(Group {
                    value: p.preview,
                    class: self.monitors[p.moving[0]].class,
                    members: p.moving.clone(),
                    moving: true,
                });
                sort_groups(&mut groups);
                groups
            }
        }
    }

    fn value_to_x(&self, value: f64, class: usize) -> f64 {
        self.value_to_t(value, class) * self.track.width_px
    }

    fn value_to_t(&self, value: f64, class: usize) -> f64 {
        // A fractional scale can end between whole-FPS caps. Its last whole
        // cap occupies the end of the track, alongside an exact divisor point.
        if self.classes[class].is_none()
            && self
                .continuous_end
                .is_some_and(|end| end == self.scale.max.floor() && value >= end)
        {
            return 1.0;
        }
        let span = self.scale.max - self.scale.min;
        if span <= 0.0 {
            return 0.0;
        }
        ((value - self.scale.min) / span).clamp(0.0, 1.0)
    }

    fn clamp_continuous(&self, value: f64) -> f64 {
        let max = self
            .continuous_end
            .unwrap_or(self.scale.max)
            .max(self.scale.min);
        value.clamp(self.scale.min, max)
    }

    // Keep an existing continuous value within bounds without moving it to the grid.
    fn allowed_value(&self, value: f64, class: usize) -> f64 {
        if self.classes[class].is_some() {
            self.snap(value, class)
        } else {
            self.clamp_continuous(value)
        }
    }

    fn x_to_value(&self, x: f64) -> f64 {
        if self.track.width_px <= 0.0 {
            return self.scale.min;
        }
        let t = (x / self.track.width_px).clamp(0.0, 1.0);
        self.scale.min + t * (self.scale.max - self.scale.min)
    }

    /// Nearest allowed value: a point of the class, or the step grid inside the range.
    fn snap(&self, value: f64, class: usize) -> f64 {
        match &self.classes[class] {
            Some(points) => points
                .iter()
                .copied()
                .min_by(|a, b| (a - value).abs().total_cmp(&(b - value).abs()))
                .unwrap_or(value),
            None => {
                let s = &self.scale;
                let grid = if s.step > 0.0 {
                    s.min + ((value - s.min) / s.step).round() * s.step
                } else {
                    value
                };
                self.clamp_continuous(grid)
            }
        }
    }

    /// The value one (big) step from `value` in direction `dir` (±1).
    fn step(&self, value: f64, dir: f64, big: bool, class: usize) -> f64 {
        let s = &self.scale;
        match &self.classes[class] {
            Some(points) => {
                let beyond = points
                    .iter()
                    .copied()
                    .filter(|&p| (p - value) * dir > 0.0 && !approx_eq(p, value));
                if big {
                    let aim = value + dir * s.big_step;
                    beyond
                        .min_by(|a, b| (a - aim).abs().total_cmp(&(b - aim).abs()))
                        .unwrap_or(value)
                } else {
                    beyond
                        .min_by(|a, b| (a - value).abs().total_cmp(&(b - value).abs()))
                        .unwrap_or(value)
                }
            }
            None => {
                let delta = if big { s.big_step } else { s.step };
                self.snap(self.clamp_continuous(value) + dir * delta, class)
            }
        }
    }
}

/// Hit for a point `(dx, dy)` from the centre of a knob with `members` monitors (y down).
/// Returns `None` outside radius `r` or if `members` is zero. A single-monitor
/// knob or counter returns [`Hit::Center`] throughout. A knob with multiple
/// sectors returns [`Hit::Center`] within [`CENTER_RATIO`] times `r` and a sector
/// by angle elsewhere, clockwise from 12 o'clock, each sector owning its start edge.
pub fn hit_test(dx: f64, dy: f64, r: f64, members: usize) -> Option<Hit> {
    let dist = dx.hypot(dy);
    if members == 0 || dist > r {
        return None;
    }
    if members == 1 || members > SECTOR_LIMIT || dist <= CENTER_RATIO * r {
        return Some(Hit::Center);
    }
    let angle = dx.atan2(-dy).rem_euclid(TAU);
    let width = TAU / members as f64;
    // The epsilon puts a point computed exactly on an edge into the sector it starts.
    let sector = ((angle / width) + 1e-9).floor() as usize % members;
    Some(Hit::Sector(sector))
}

/// Short unique labels for connector names, in input order: the first letter of
/// the connector type plus its number (`HDMI-A-1` → `H1`, `eDP-1` → `E1`), a
/// two-letter type kept whole (`DP-1` → `DP1`). Colliding labels grow, for the
/// colliding names only: segment initials (`HDMI-A-1`/`HDMI-B-1` → `HA1`/`HB1`),
/// then the whole type (`VGA1`/`VIRTUAL1`), then the full name.
pub fn short_labels(names: &[&str]) -> Vec<String> {
    let mut levels = vec![0u8; names.len()];
    loop {
        let labels: Vec<String> = names
            .iter()
            .zip(&levels)
            .map(|(n, &l)| label_at(n, l))
            .collect();
        let mut grew = false;
        for i in 0..names.len() {
            let clash = labels
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && *other == labels[i]);
            if clash && levels[i] < 3 {
                levels[i] += 1;
                grew = true;
            }
        }
        if !grew {
            return labels;
        }
    }
}

fn label_at(name: &str, level: u8) -> String {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (kind, number) = name.split_at(name.len() - digits);
    let kind = kind.trim_end_matches('-');
    let whole: String = kind
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_uppercase();
    let first: String = whole.chars().take(1).collect();
    let prefix = match level {
        0 if whole.len() <= 2 => whole,
        0 => first,
        1 => kind
            .split('-')
            .filter_map(|seg| seg.chars().find(char::is_ascii_alphanumeric))
            .map(|c| c.to_ascii_uppercase())
            .collect(),
        2 => whole,
        _ => return name.to_owned(),
    };
    format!("{prefix}{number}")
}

/// SVG path commands of sector `i` of `n` for a knob of radius `r`, in a
/// `2r × 2r` box with the centre at `(r, r)` (Slint `Path { commands: … }` with
/// `viewbox-width/height: 2r`). Sectors go clockwise from 12 o'clock; `n == 1`
/// is the full circle; `i >= n` gives an empty string.
pub fn sector_path(i: usize, n: usize, r: f64) -> String {
    if i >= n {
        return String::new();
    }
    let (rs, c) = (num(r), num(r));
    let point = |a: f64| format!("{} {}", num(r + r * a.sin()), num(r - r * a.cos()));
    if n == 1 {
        return format!(
            "M {top} A {rs} {rs} 0 1 1 {bottom} A {rs} {rs} 0 1 1 {top} Z",
            top = point(0.0),
            bottom = point(TAU / 2.0),
        );
    }
    let width = TAU / n as f64;
    let (a0, a1) = (i as f64 * width, (i + 1) as f64 * width);
    let large = u8::from(width > TAU / 2.0);
    format!(
        "M {c} {c} L {} A {rs} {rs} 0 {large} 1 {} Z",
        point(a0),
        point(a1)
    )
}

/// The "multiple of the monitor rate" points: `refresh / n` for `n = 1..=8`,
/// ascending.
pub fn refresh_divisors(refresh: f64) -> Vec<f64> {
    (1..=8).rev().map(|n| refresh / f64::from(n)).collect()
}

/// A number for path commands: at most three decimals, no trailing zeros, no `-0`.
fn num(v: f64) -> String {
    trim_decimals(format!("{v:.3}"))
}

fn value_text(v: f64) -> String {
    trim_decimals(format!("{v:.2}"))
}

fn trim_decimals(s: String) -> String {
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    };
    if s == "-0" { "0".to_owned() } else { s }
}

fn approx_eq(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

fn normalize_points(mut points: Vec<f64>) -> Vec<f64> {
    points.retain(|p| p.is_finite());
    points.sort_by(f64::total_cmp);
    points.dedup_by(|a, b| approx_eq(*a, *b));
    points
}

fn same_points(a: &Option<Vec<f64>>, b: &Option<Vec<f64>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.len() == b.len() && a.iter().zip(b).all(|(x, y)| approx_eq(*x, *y)),
        _ => false,
    }
}

fn name_order(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

fn sort_groups(groups: &mut [Group]) {
    groups.sort_by(|a, b| {
        a.value
            .total_cmp(&b.value)
            .then_with(|| a.members[0].cmp(&b.members[0]))
    });
}

#[cfg(test)]
mod tests;
