//! The window controller: owns the catalog, the manager state and the view models.
//!
//! Everything here runs on the UI thread. Background threads (scan, thumbnails,
//! previews, the manager link) post results with `slint::invoke_from_event_loop`,
//! which lands in [`with_app`] and from there in an `App` method.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use wlr_control::protocol::{
    ApplyMode, Assignment, DesktopMode, Inspect, ManagerPower, ManagerSettings, OutputInfo,
    OutputSet, PlaybackRateSupport, PropertyValue, RecentWallpapers, Reply, Request, Status,
    Target, TransactionPhase,
};
use wlr_gui::{
    apply_truth::{self, EarlyFailures, Feedback, Kind, Notice, Sent},
    assign::{self, ApplyChoice, Settings},
    capability,
    catalog::{
        cache::VerdictCache,
        compat::{self, Compat},
        library::{self, Library},
        project::ProjectType,
        query::{self, KindFilter, Query, RatingFilter, Sort, SupportFilter},
        scan::{self, CatalogEntry},
        search,
    },
    errors::{self, ErrorKey},
    i18n::{self, LanguageChoice},
    inflight::{Gate, Start},
    instance::{Launch, Page},
    knobs, layout,
    link::{Failure, FailureKind, Generation, InspectJob, LinkEvent, ManagerLink, Ticket},
    model::{self, OutputView},
    multi_edit::{Action, ForgetConfirm},
    onboarding,
    prefs::{Ledger, Prefs},
    problem,
    prop_reset::{self, Reset},
    properties::{self, Property, PropertyKind},
    rejected,
    save_errors::{SaveErrors, UserFile},
    settings_keeper::{self, Keeper, News, Seen, Trouble},
    toasts, tr,
    window_state::{self, WindowState},
};
use wlr_host_env::steam::{Source, SourceKind, SteamLibraries};

use crate::{
    AppWindow, Backend, CardData, CardGridData, DetailsData, MonitorData, RejectedData,
    ServiceBackend, SourceRow, ToastData,
    frame_stats::FrameStats,
    media::{self, FrameReady, Player, ThumbPool, ThumbReady},
    raise, view,
};

#[path = "a11y_ui.rs"]
mod a11y_ui;
#[path = "knobs_ui.rs"]
mod knobs_ui;
#[path = "onboarding_ui.rs"]
mod onboarding_ui;
#[path = "rate_ui.rs"]
mod rate_ui;
#[path = "sound_ui.rs"]
mod sound_ui;

/// Map box used for monitor rectangles; Slint scales the fractions.
const MAP_WIDTH: f32 = 1000.0;
const MAP_HEIGHT: f32 = 420.0;
/// Steady-state toast limit once the pointer leaves the stack.
const MAX_TOASTS: usize = 4;
/// Toast codes (`ToastText.title` in app.slint) of failed writes (decision `gui/write-errors-reported`).
const TOAST_PREFS_NOT_SAVED: i32 = 40;
const TOAST_VERDICTS_NOT_SAVED: i32 = 41;
/// Property previews per second while dragging (protocol limit: 15).
const PREVIEW_INTERVAL: Duration = Duration::from_millis(70);
/// Maximum wait for a status that includes an accepted machine-wide edit.
const MANAGER_EDIT_PENDING_LIMIT: Duration = Duration::from_secs(150);
const FORGET_STATUS_RETRY: Duration = Duration::from_secs(5);
/// Largest preview size decoded for cards and the details panel (physical px).
pub const CARD_THUMB_PX: u32 = 420;
pub const PREVIEW_PX: u32 = 720;
/// Pause after a search keystroke before the grid is filtered again.
const QUERY_DEBOUNCE: Duration = Duration::from_millis(150);
/// Tags shown in the details panel.
const MAX_DETAIL_TAGS: usize = 8;

thread_local! {
    static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
}

/// Runs `f` on the controller if it exists (UI thread only).
pub fn with_app(f: impl FnOnce(&mut App) + 'static) {
    let app = APP.with(|cell| cell.borrow().clone());
    if let Some(app) = app {
        match app.try_borrow_mut() {
            Ok(mut app) => f(&mut app),
            Err(_) => {
                // Re-entered from a callback fired while the controller is busy:
                // retry on the next event loop turn instead of panicking.
                Timer::single_shot(Duration::ZERO, move || with_app(f));
            }
        }
    }
}

/// The property whose field has the focus.
#[cfg(all(test, target_os = "linux"))]
pub fn typing_in() -> Option<String> {
    APP.with_borrow(|app| {
        let app = app.as_ref()?.borrow();
        app.typing.as_ref().map(|typing| typing.name.clone())
    })
}

/// Posts `f` to the UI thread from any thread.
pub fn post(f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(f));
}

/// Paths and options from the command line.
pub struct Options {
    pub socket: Option<PathBuf>,
    /// Page, selection and apply options; a later launch forwards its own.
    pub launch: Launch,
    /// A state for screenshot scripts (`WLR_GUI_DEMO`). Once the catalog is
    /// scanned, `query=TEXT` types a search and `scroll=PX` scrolls the grid
    /// by PX every 16 ms, round and round (for measurements), `language=N`
    /// moves the language switch to N (0 system, 1 English, 2 Russian) and
    /// `wizard=N` opens the setup wizard on step N (0 library, 1 assets,
    /// 2 monitor, 3 first wallpaper; with N 3 the first recommendation is chosen);
    /// once monitors are known, `check=A,B` checks those monitors for the panel and
    /// `forget=OUTPUT` shows the pending Forget dialog for a disconnected monitor
    /// without sending a `forget-output` request.
    pub demo: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Pending {
    /// "Apply" waits for the assignment's first frames ([`Feedback`]).
    Apply {
        label: String,
    },
    /// Settings of a monitor. The toast waits for `committed`.
    Settings {
        output: String,
    },
    /// A knob of several monitors sent on release or key (`knobs_ui`): like
    /// [`Self::Settings`], but the panel's unsaved edits stay.
    Knob {
        output: String,
    },
    Remove {
        output: String,
    },
    /// `forget-output` of disconnected monitors (accepted, no transaction).
    Forget {
        outputs: Vec<String>,
    },
    Stop,
    Start,
    Recover,
    Pause {
        pause: bool,
    },
    DesktopPolicy,
    Property,
    /// Re-read the selected wallpaper's effective values on success.
    Reset {
        project: PathBuf,
    },
    Preset,
    /// `set-wallpaper-audio` of the wallpaper `key` (the details panel's
    /// «Sound»); its sender sends the next edit on the reply.
    WallpaperAudio {
        key: PathBuf,
    },
    GlobalSettings,
    /// A machine-wide switch saved on the reply. Outputs that move between
    /// processes report their own `transaction` events.
    ManagerSwitch,
    /// «Set» on the wizard's last step; `label` is "title → output".
    FirstWallpaper {
        label: String,
    },
}

impl Pending {
    fn watch_label(&self) -> Option<(&str, Kind)> {
        match self {
            Self::Apply { label } => Some((label, Kind::Wallpaper)),
            Self::FirstWallpaper { label } => Some((label, Kind::FirstWallpaper)),
            Self::Settings { output } | Self::Knob { output } => Some((output, Kind::Settings)),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CommandToast<'a> {
    Info { code: i32, arg: &'a str },
    Error { code: i32, error: ErrorKey },
}

fn command_failure_toast<'a>(
    failure: &Failure,
    pending: &'a PendingRequest,
    online: bool,
) -> CommandToast<'a> {
    let code = match failure.kind {
        FailureKind::Pending { .. } => {
            return match (pending.watch.as_ref(), pending.action.watch_label()) {
                (Some(_), Some((label, _))) => CommandToast::Info {
                    code: 34,
                    arg: label,
                },
                _ => CommandToast::Info { code: 35, arg: "" },
            };
        }
        FailureKind::Refused if matches!(pending.action, Pending::Property) => 20,
        FailureKind::Refused => 10,
        FailureKind::Failed => 11,
        FailureKind::Lost => 12,
        FailureKind::TimedOut if online => {
            return CommandToast::Error {
                code: 33,
                error: ErrorKey::CommandTimedOut,
            };
        }
        FailureKind::NotRunning
        | FailureKind::NoAddress
        | FailureKind::Unavailable
        | FailureKind::TimedOut => 13,
        FailureKind::Other => 15,
    };
    CommandToast::Error {
        code,
        error: errors::failure_key(failure),
    }
}

/// Shows assignment progress while its watch is waiting without a reported failure.
fn done_info_toast<'a>(
    toast: Option<&CommandToast<'a>>,
    show_progress: bool,
) -> Option<(i32, &'a str)> {
    match toast {
        Some(&CommandToast::Info { code, arg }) if code != 34 || show_progress => Some((code, arg)),
        _ => None,
    }
}

struct PendingRequest {
    action: Pending,
    watch: Option<(apply_truth::Batch, Sent)>,
    /// Evidence from this request's own subscription while its result is due.
    disconnected: Option<Rc<EarlyFailures>>,
}

fn disconnect_requests(
    pending: &mut HashMap<Ticket, PendingRequest>,
    feedback: &mut Feedback,
) -> Vec<Notice> {
    let failures = Rc::new(feedback.take_early_failures());
    pending.retain(|_, request| {
        if request.watch.is_none() {
            return false;
        }
        // A later disconnect can carry the same revisions from a new manager.
        request
            .disconnected
            .get_or_insert_with(|| Rc::clone(&failures));
        true
    });
    feedback.disconnected()
}

#[derive(Debug, PartialEq, Eq)]
enum CommandScope {
    Independent,
    Subscription(Generation),
}

impl CommandScope {
    fn for_request(request: &Request, generation: Option<Generation>) -> Option<Self> {
        match request {
            Request::SetAssignment { .. }
            | Request::SetSettings { .. }
            | Request::SetWallpaperAudio { .. } => generation.map(Self::Subscription),
            _ => Some(Self::Independent),
        }
    }
}

struct DoneState<'a> {
    pending: &'a mut HashMap<Ticket, PendingRequest>,
    manager_edit: Option<Ticket>,
    monitor_actions: &'a mut Gate<Ticket>,
    forget_confirm: &'a mut ForgetConfirm,
    forget_deadline: Instant,
}

impl DoneState<'_> {
    fn take_pending(
        self,
        ticket: Ticket,
        result: Result<(), &Failure>,
        is_current_generation: impl FnOnce() -> bool,
        sync_actions: impl FnOnce(&ForgetConfirm, &Gate<Ticket>, bool),
    ) -> Option<PendingRequest> {
        // Offline drops the pending entries of destructive actions, but their
        // monitors stay reserved until their own Done.
        if self.monitor_actions.finish(&ticket) {
            let read_forget_status =
                self.forget_confirm
                    .finish_action(ticket, result, self.forget_deadline);
            sync_actions(
                self.forget_confirm,
                self.monitor_actions,
                read_forget_status,
            );
        }
        if self.manager_edit == Some(ticket) && !is_current_generation() {
            // The watcher has already lost the subscription. Offline settles the queue.
            return None;
        }
        self.pending.remove(&ticket)
    }
}

fn is_applying(pending: &HashMap<Ticket, PendingRequest>, feedback: &Feedback) -> bool {
    pending
        .values()
        .any(|p| matches!(p.action, Pending::Apply { .. }))
        || feedback.has_accepted_pending(Kind::Wallpaper)
}

/// Blocks applying until the current connection supplies monitor status.
fn apply_block_reason(
    online: bool,
    status_known: bool,
    views_empty: bool,
    selected_count: usize,
    compat: Option<&Compat>,
    applying: bool,
) -> i32 {
    if !online {
        1
    } else if !status_known {
        6
    } else if views_empty {
        5
    } else if selected_count == 0 {
        2
    } else if let Some(Compat::Unsupported { reason }) = compat {
        if *reason == compat::UnsupportedReason::BrowserPackage {
            7
        } else {
            3
        }
    } else if applying {
        4
    } else {
        0
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FormFailure {
    Refilled,
    ReloadKnob,
    Unchanged,
}

impl PendingRequest {
    fn new(
        action: Pending,
        request: &Request,
        views: &[OutputView],
        feedback: &mut Feedback,
    ) -> Self {
        let watch = action.watch_label().and_then(|(label, kind)| {
            let sent = Sent::of(request)?;
            let connected = sent
                .outputs()
                .filter(|name| views.iter().any(|v| &v.name == *name && v.is_connected()))
                .cloned();
            let batch = feedback.begin(label.to_owned(), kind, connected);
            Some((batch, sent))
        });
        Self {
            action,
            watch,
            disconnected: None,
        }
    }

    fn failure_toast(&self, failure: &Failure, online: bool) -> Option<CommandToast<'_>> {
        if matches!(self.action, Pending::Forget { .. })
            || sound_ui::quiet_failure(&self.action, failure)
            || (self.disconnected.is_some()
                && !matches!(
                    failure.kind,
                    FailureKind::NotRunning | FailureKind::NoAddress | FailureKind::Unavailable
                ))
        {
            return None;
        }
        Some(command_failure_toast(failure, self, online))
    }

    fn finish_watch(
        &self,
        feedback: &mut Feedback,
        result: &Result<Reply, Failure>,
        now: Instant,
    ) -> Vec<Notice> {
        let Some((batch, sent)) = &self.watch else {
            return Vec::new();
        };
        if let Some(failures) = &self.disconnected {
            if let Err(Failure {
                kind: FailureKind::Pending { revision },
                ..
            }) = result
                && !failures.cover(sent, *revision)
                && let Some((label, _)) = self.action.watch_label()
            {
                return vec![Notice::Unknown {
                    label: label.to_owned(),
                }];
            }
            return Vec::new();
        }
        match result {
            Ok(Reply::Accepted { revision, .. }) => feedback.accepted_in(*batch, sent, *revision),
            Err(Failure {
                kind: FailureKind::Pending { revision },
                ..
            }) => feedback.accepted_pending_in(*batch, sent, *revision, now),
            _ => {
                feedback.refused(*batch);
                Vec::new()
            }
        }
    }

    /// A conflict refills the affected form with the manager's current assignment.
    fn form_failure(
        &self,
        failure: &Failure,
        form: &mut wlr_gui::precondition::Form,
        status: Option<&Status>,
    ) -> FormFailure {
        let (Pending::Settings { .. } | Pending::Knob { .. }, Some((_, sent))) =
            (&self.action, &self.watch)
        else {
            return FormFailure::Unchanged;
        };
        let outputs: Vec<_> = sent.outputs().map(String::as_str).collect();
        if form.on_failure(failure, &outputs, status) {
            FormFailure::Refilled
        } else if matches!(self.action, Pending::Knob { .. })
            && failure.code != Some(wlr_control::protocol::ErrorCode::Conflict)
            && form.contains_outputs(&outputs)
        {
            FormFailure::ReloadKnob
        } else {
            FormFailure::Unchanged
        }
    }
}

enum ManagerEdit {
    Power(ManagerPower),
    SharedProcesses(bool),
    Pointer(bool),
    /// `manager.recent.keep`.
    Recent(u32),
}

impl ManagerEdit {
    fn apply(&self, settings: &mut ManagerSettings) {
        match self {
            Self::Power(power) => settings.power = Some(power.clone()),
            Self::SharedProcesses(on) => {
                settings.shared_processes = (!*on).then_some(false);
            }
            Self::Pointer(on) => {
                settings.pointer = (!*on).then_some(false);
            }
            Self::Recent(keep) => {
                let recent = RecentWallpapers {
                    keep: (*keep != RecentWallpapers::DEFAULT_KEEP).then_some(*keep),
                    ..settings.recent.unwrap_or_default()
                };
                settings.recent = (recent != RecentWallpapers::default()).then_some(recent);
            }
        }
    }

    fn request(&self, current: &ManagerSettings) -> Request {
        let mut manager = current.clone();
        self.apply(&mut manager);
        Request::SetSettings { manager }
    }

    fn already_shown(&self, settings: &ManagerSettings) -> bool {
        match self {
            Self::Power(power) => {
                let defaults = ManagerPower::default();
                let shown = view::global_fields_of(settings.power.as_ref().unwrap_or(&defaults));
                *power == view::global_power_from(&shown)
            }
            Self::SharedProcesses(on) => *on == settings.shared_processes_or_default(),
            Self::Pointer(on) => *on == settings.pointer_or_default(),
            Self::Recent(keep) => *keep == recent_keep(settings),
        }
    }
}

/// How many recent wallpapers `settings` keep ready.
fn recent_keep(settings: &ManagerSettings) -> u32 {
    settings.recent.unwrap_or_default().keep_or_default()
}

#[derive(Debug, PartialEq, Eq)]
enum ManagerEditLoss {
    Unsent,
    Unknown,
    UnknownWithUnsent,
}

#[derive(Default)]
struct ManagerEditQueue {
    edits: VecDeque<ManagerEdit>,
    in_flight: Option<Ticket>,
    /// The front edit stays in the settings view until this wait ends.
    awaiting_status: Option<ManagerEditWait>,
}

struct ManagerEditWait {
    ticket: Ticket,
    revision: u64,
    phase: ManagerEditWaitPhase,
}

enum ManagerEditWaitPhase {
    Waiting(Instant),
    Due,
    Reading,
}

enum PendingStatus {
    Apply(apply_truth::Batch),
    ManagerEdit(Ticket),
    Forget { requested_at: Instant },
}

enum ForgetStatusSource {
    Subscription,
    Read { requested_at: Instant },
}

impl ManagerEditQueue {
    fn effective_settings(&self, current: &ManagerSettings) -> ManagerSettings {
        settings_with_edits(current, &self.edits)
    }

    fn enqueue(&mut self, edit: ManagerEdit, current: &ManagerSettings) {
        let mut keep_front = self.in_flight.is_some() || self.awaiting_status.is_some();
        self.edits.retain(|queued| {
            std::mem::take(&mut keep_front)
                || std::mem::discriminant(queued) != std::mem::discriminant(&edit)
        });
        if !edit.already_shown(&self.effective_settings(current)) {
            self.edits.push_back(edit);
        }
    }

    fn next_request(
        &mut self,
        status: Option<&Status>,
        now: Instant,
    ) -> Option<(Request, Pending)> {
        // Each request replaces the whole section, so wait for the status to
        // include a pending save before using it as the base for the next edit.
        if self.in_flight.is_some() {
            return None;
        }
        let status = status?;
        if let Some(wait) = &mut self.awaiting_status {
            if status.revision < wait.revision {
                if matches!(wait.phase, ManagerEditWaitPhase::Waiting(deadline) if now >= deadline)
                {
                    wait.phase = ManagerEditWaitPhase::Due;
                }
                return None;
            }
            self.awaiting_status = None;
            self.edits.pop_front();
        }
        let edit = self.edits.front()?;
        let request = edit.request(&status.settings);
        let pending = match edit {
            ManagerEdit::Power(_) => Pending::GlobalSettings,
            ManagerEdit::SharedProcesses(_) | ManagerEdit::Pointer(_) | ManagerEdit::Recent(_) => {
                Pending::ManagerSwitch
            }
        };
        Some((request, pending))
    }

    fn complete(&mut self, ticket: Ticket, result: &Result<Reply, Failure>, now: Instant) -> bool {
        if self.in_flight != Some(ticket) {
            return false;
        }
        self.in_flight = None;
        if let Err(Failure {
            kind: FailureKind::Pending { revision },
            ..
        }) = result
        {
            self.awaiting_status = Some(ManagerEditWait {
                ticket,
                revision: *revision,
                phase: ManagerEditWaitPhase::Waiting(now + MANAGER_EDIT_PENDING_LIMIT),
            });
        } else {
            self.edits.pop_front();
        }
        true
    }

    fn start_status_read(&mut self) -> Option<Ticket> {
        let wait = self.awaiting_status.as_mut()?;
        if !matches!(wait.phase, ManagerEditWaitPhase::Due) {
            return None;
        }
        wait.phase = ManagerEditWaitPhase::Reading;
        Some(wait.ticket)
    }

    fn finish_status_read(&mut self, ticket: Ticket) -> Option<ManagerEditLoss> {
        // A sufficient snapshot already advanced the queue through next_request.
        let wait = self.awaiting_status.as_ref()?;
        if wait.ticket != ticket || !matches!(wait.phase, ManagerEditWaitPhase::Reading) {
            return None;
        }
        self.discard_edits()
    }

    fn disconnected(&mut self) -> Option<ManagerEditLoss> {
        self.discard_edits()
    }

    fn discard_edits(&mut self) -> Option<ManagerEditLoss> {
        let sent = self.in_flight.take().is_some() || self.awaiting_status.is_some();
        self.awaiting_status = None;
        let loss = match (sent, self.edits.len()) {
            (_, 0) => None,
            (false, _) => Some(ManagerEditLoss::Unsent),
            (true, 1) => Some(ManagerEditLoss::Unknown),
            (true, _) => Some(ManagerEditLoss::UnknownWithUnsent),
        };
        self.edits.clear();
        loss
    }
}

struct AssignedDetails {
    project: PathBuf,
    assignment: Assignment,
    inspection: EffectiveInspect,
}

struct LaunchApply {
    selector: Option<String>,
    target: LaunchTarget,
    all_monitors: bool,
    inspection: LaunchInspection,
}

enum LaunchTarget {
    Resolve,
    Project(PathBuf),
    Missing,
}

#[derive(Clone, Copy)]
enum LaunchInspection {
    Needed,
    Pending(Ticket),
    Ready(assign::Content),
}

impl LaunchApply {
    fn capture(
        selector: Option<String>,
        selected: Option<&CatalogEntry>,
        all_monitors: bool,
    ) -> Self {
        let target = if selector.is_some() {
            LaunchTarget::Resolve
        } else {
            selected.map_or(LaunchTarget::Missing, |entry| {
                LaunchTarget::Project(entry.dir.clone())
            })
        };
        Self {
            selector,
            target,
            all_monitors,
            inspection: LaunchInspection::Needed,
        }
    }

    fn resolve(&mut self, entries: &[CatalogEntry], rows: &[usize]) -> Option<usize> {
        if !matches!(self.target, LaunchTarget::Resolve) {
            return None;
        }
        let entry = self.selector.as_deref().and_then(|selector| {
            let needle = search::normalize(selector);
            rows.iter()
                .copied()
                .chain(0..entries.len())
                .find(|&i| search::normalize(&entries[i].meta.title).contains(&needle))
        });
        self.target = entry.map_or(LaunchTarget::Missing, |i| {
            LaunchTarget::Project(entries[i].dir.clone())
        });
        entry
    }

    fn entry(&self, entries: &[CatalogEntry]) -> Option<usize> {
        let LaunchTarget::Project(project) = &self.target else {
            return None;
        };
        entries.iter().position(|entry| entry.dir == *project)
    }

    fn inspection_failed(
        &mut self,
        ticket: Option<Ticket>,
        result: &Result<Box<Inspect>, Failure>,
    ) -> bool {
        if !matches!(self.inspection, LaunchInspection::Pending(pending) if ticket == Some(pending))
        {
            return false;
        }
        let Ok(inspect) = result else {
            return true;
        };
        if matches!(
            &inspect.verdict,
            wlr_control::protocol::Verdict::Unsupported { .. }
        ) {
            return true;
        }
        self.inspection = LaunchInspection::Ready(assign::Content::of(inspect));
        false
    }
}

enum EffectiveInspect {
    Loading(Ticket),
    Ready(Box<Inspect>),
    Failed,
}

impl AssignedDetails {
    fn matches(&self, project: &Path, assignment: &Assignment) -> bool {
        self.project == project
            && self.assignment.output == assignment.output
            && self.assignment.project == assignment.project
            && self.assignment.preset == assignment.preset
            && self.assignment.dependencies == assignment.dependencies
            && self.assignment.assets == assignment.assets
            && self.assignment.properties == assignment.properties
    }

    fn receive(&mut self, ticket: Ticket, result: Result<Box<Inspect>, Failure>) -> bool {
        if !matches!(self.inspection, EffectiveInspect::Loading(current) if current == ticket) {
            return false;
        }
        self.inspection = match result {
            Ok(inspect) => EffectiveInspect::Ready(inspect),
            Err(_) => EffectiveInspect::Failed,
        };
        true
    }

    fn ready(&self) -> Option<&Inspect> {
        match &self.inspection {
            EffectiveInspect::Ready(inspect) => Some(inspect),
            _ => None,
        }
    }
}

struct CatalogCards {
    flat: Rc<VecModel<CardData>>,
    columns: i32,
    chunks: Vec<Rc<VecModel<CardData>>>,
}

impl CatalogCards {
    fn new(columns: i32) -> Self {
        Self {
            flat: Rc::new(VecModel::default()),
            columns: columns.max(1),
            chunks: Vec::new(),
        }
    }

    fn replace(&mut self, cards: Vec<CardData>) -> CardGridData {
        self.flat.set_vec(cards);
        self.rebuild_grid(self.columns)
    }

    fn rebuild_grid(&mut self, columns: i32) -> CardGridData {
        self.columns = columns.max(1);
        self.chunks = chunk_cards(&self.flat, self.columns as usize);
        // Share the chunks with Slint so a single card update reaches just its delegate.
        let rows: VecModel<_> = self
            .chunks
            .iter()
            .map(|chunk| ModelRc::from(Rc::clone(chunk)))
            .collect();
        CardGridData {
            columns: self.columns,
            rows: ModelRc::new(rows),
        }
    }

    fn set_row_data(&self, row: usize, card: CardData) {
        let columns = self.columns as usize;
        let chunk = &self.chunks[row / columns];
        let column = row % columns;
        if chunk.row_data(column).as_ref() != Some(&card) {
            self.flat.set_row_data(row, card.clone());
            chunk.set_row_data(column, card);
        }
    }
}

fn chunk_cards(cards: &VecModel<CardData>, columns: usize) -> Vec<Rc<VecModel<CardData>>> {
    let chunk_count = cards.row_count().div_ceil(columns);
    let mut cards = cards.iter();
    (0..chunk_count)
        .map(|_| Rc::new(cards.by_ref().take(columns).collect()))
        .collect()
}

/// The property field with the focus and what is typed there, if anything.
struct Typing {
    name: String,
    text: Option<String>,
}

pub struct App {
    window: slint::Weak<AppWindow>,
    frame_stats: Option<FrameStats>,
    link: Option<ManagerLink>,
    thumbs: Option<ThumbPool>,
    hover_player: Option<Player>,
    selected_player: Option<Player>,
    hover_timer: Timer,
    /// Pause after a search keystroke before the grid follows.
    query_timer: Timer,
    toast_timers: Vec<(i32, Timer)>,
    prefs: Prefs,
    /// What of them is in the settings file.
    ledger: Ledger,
    settings_path: Option<PathBuf>,
    settings_trouble: Option<Trouble>,
    /// Writes and watches the settings file.
    keeper: Option<Keeper>,
    /// The latest [`Keeper::change`]: older news of the file are out of date.
    settings_calls: u64,
    state: WindowState,
    state_path: Option<PathBuf>,
    /// Home directory, shown as `~` in paths.
    home: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    verdicts_path: Option<PathBuf>,
    /// Failed writes of the settings and the verdicts (decision `gui/write-errors-reported`).
    save_errors: SaveErrors,
    pending_select: Option<String>,
    all_monitors: bool,
    pending_apply: Option<LaunchApply>,

    // Catalog.
    catalog_scanned: bool,
    steam: SteamLibraries,
    entries: Vec<CatalogEntry>,
    compat: Vec<Compat>,
    verdicts: VerdictCache,
    verdicts_dirty: usize,
    prefetching: HashSet<PathBuf>,
    /// Wallpapers of monitors inspected for the monitors page (asked once).
    monitor_inspects: HashSet<PathBuf>,
    images: HashMap<usize, Image>,
    rows: Vec<usize>,
    /// Folded words of the search the grid shows (for highlighting).
    search_words: Vec<String>,
    cards: CatalogCards,
    tags: Vec<String>,
    selected: Option<usize>,
    hover: Option<usize>,

    // Manager.
    online: bool,
    generation: Option<Generation>,
    was_online: bool,
    status: Option<Status>,
    /// Newest committed assignment of each target: hides older rejections.
    accepted: rejected::Accepted,
    /// Accepted "Apply" requests followed to their first frame or rollback.
    feedback: Feedback,
    outputs: Vec<OutputInfo>,
    views: Vec<OutputView>,
    monitors: Rc<VecModel<MonitorData>>,
    targets: BTreeSet<String>,
    targets_touched: bool,
    inspected: HashMap<PathBuf, Inspect>,
    /// Effective inspections for the per-monitor pointer switch.
    monitor_pointer_inspects: HashMap<String, AssignedDetails>,
    inspecting: Option<PathBuf>,
    pending: HashMap<Ticket, PendingRequest>,
    /// Fresh status reads started by accepted-pending deadlines.
    pending_status: HashMap<Ticket, PendingStatus>,
    manager_edits: ManagerEditQueue,
    applying: bool,

    // Details.
    props: Vec<Property>,
    /// The property field with the focus.
    typing: Option<Typing>,
    assigned_details: Option<AssignedDetails>,
    last_preview: Option<Instant>,
    /// «Sound» of the selected wallpaper (`sound_ui`).
    sound: sound_ui::SoundUi,

    // Monitors page.
    monitor_index: usize,
    /// What the settings fields were filled with, and the assignment they
    /// are based on (`expected_assignment` of the save).
    form: wlr_gui::precondition::Form,
    /// Placements dropped by a change to a wallpaper without placement.
    fit_memory: wlr_gui::fit::Memory,
    /// Refresh rate (mHz) of the monitor whose settings are edited, for the
    /// frame-rate prognosis.
    lead_refresh_mhz: Option<u32>,
    settings_busy: bool,
    /// Screenshot state still to open (see [`Options::demo`]).
    demo: Option<String>,
    /// Drives `scroll=PX` of [`Options::demo`].
    demo_timer: Timer,
    /// The setup wizard while it is open (see `onboarding_ui`).
    wizard: Option<onboarding::Wizard>,
    wizard_apply: Option<apply_truth::Batch>,
    /// Its recommended wallpapers (indexes into `entries`).
    wizard_picks: Vec<usize>,
    /// Candidates the wizard asked the engine about.
    wizard_checking: HashSet<PathBuf>,
    /// The wizard opened by itself in this run already (a rescan does not reopen it).
    wizard_shown: bool,
    /// `WLR_GUI_DEMO=wizard=3`: choose the first recommendation once there is one.
    wizard_demo_pick: bool,

    monitor_actions: Gate<Ticket>,
    /// The «Forget» question and its reply.
    forget_confirm: ForgetConfirm,
    forget_status_timer: Timer,

    /// The «Speed of effects» card (see `rate_ui`).
    rate: rate_ui::RateUi,
    /// The colored sliders of several checked monitors (see `knobs_ui`).
    knobs: knobs_ui::KnobsUi,

    toast_stack: toasts::Stack<RejectedData>,
    toasts: Rc<VecModel<ToastData>>,
}

impl App {
    /// Creates the controller, wires callbacks and starts background work.
    pub fn install(window: &AppWindow, options: Options) -> anyhow::Result<()> {
        let cache_dir = wlr_gui::paths::cache_dir();
        let settings_path = settings_keeper::file();
        let seen = settings_path.as_deref().map(Seen::now);
        let home = wlr_gui::paths::home();
        let prefs = seen
            .as_ref()
            .and_then(|seen| seen.settings.as_ref())
            .map(|settings| Prefs::of(settings, home.as_deref()))
            .unwrap_or_default();
        let mut ledger = Ledger::default();
        ledger.seen(prefs.clone());
        let state_path = window_state::file();
        let mut state = state_path
            .as_deref()
            .map(WindowState::load)
            .unwrap_or_default();
        // Somebody has brought their settings along: there is nothing to set up.
        state.setup_done |= seen.as_ref().is_some_and(|seen| seen.exists);
        let mut verdicts_path = cache_dir.as_ref().map(|dir| dir.join("verdicts-v1.json"));
        let verdicts = match verdicts_path.as_deref().map(VerdictCache::load).transpose() {
            Ok(cache) => cache.unwrap_or_default(),
            Err(error) => {
                eprintln!("wallarium-picker: {error}; using an empty verdict cache");
                verdicts_path = None;
                VerdictCache::default()
            }
        };

        let monitors = Rc::new(VecModel::<MonitorData>::default());
        let toasts = Rc::new(VecModel::<ToastData>::default());
        let backend = window.global::<Backend>();
        let cards = CatalogCards::new(backend.get_requested_grid_columns());
        backend.set_cards(ModelRc::from(Rc::clone(&cards.flat)));
        backend.set_monitors(ModelRc::from(Rc::clone(&monitors)));
        backend.set_toasts(ModelRc::from(toasts.clone()));
        backend.set_app_version(env!("CARGO_PKG_VERSION").into());
        show_limits(&backend);
        show_global_fields(
            &backend,
            &view::global_fields_of(&wlr_control::protocol::ManagerPower::default()),
        );
        let launch = options.launch;
        backend.set_page(page_code(launch.page));
        let (pending_select, pending_apply) = if launch.apply {
            (
                None,
                Some(LaunchApply::capture(
                    launch.select,
                    None,
                    launch.all_monitors,
                )),
            )
        } else {
            (launch.select, None)
        };
        backend.set_sort(match Sort::from(state.sort) {
            Sort::Title => 0,
            Sort::Recent => 1,
            Sort::Kind => 2,
        });
        backend.set_rating_filter(match RatingFilter::from(state.rating) {
            RatingFilter::All => 0,
            RatingFilter::HideMature => 1,
            RatingFilter::EveryoneOnly => 2,
        });
        backend.set_hide_unsupported(state.hide_unsupported);
        backend.set_prefetch_verdicts(prefs.prefetch_verdicts);
        backend.set_map_aspect(MAP_HEIGHT / MAP_WIDTH);
        // Before the first label is read: the bundled translations exist once
        // the window does.
        backend.set_language_choice(prefs.language.index());
        apply_language(prefs.language.resolve());
        backend.set_tags(view::strings([backend.get_all_tags_label()]));

        let app = App {
            window: window.as_weak(),
            frame_stats: FrameStats::install(window),
            link: None,
            thumbs: None,
            hover_player: None,
            selected_player: None,
            hover_timer: Timer::default(),
            query_timer: Timer::default(),
            toast_timers: Vec::new(),
            ledger,
            prefs,
            settings_path,
            settings_trouble: seen.and_then(|seen| seen.trouble),
            keeper: None,
            settings_calls: 0,
            state,
            state_path,
            home: wlr_gui::paths::home(),
            cache_dir: cache_dir.clone(),
            verdicts_path,
            save_errors: SaveErrors::default(),
            pending_select,
            all_monitors: launch.all_monitors,
            pending_apply,
            catalog_scanned: false,
            steam: SteamLibraries::default(),
            entries: Vec::new(),
            compat: Vec::new(),
            verdicts,
            verdicts_dirty: 0,
            prefetching: HashSet::new(),
            monitor_inspects: HashSet::new(),
            images: HashMap::new(),
            rows: Vec::new(),
            search_words: Vec::new(),
            cards,
            tags: Vec::new(),
            selected: None,
            hover: None,
            online: false,
            generation: None,
            was_online: false,
            status: None,
            accepted: rejected::Accepted::default(),
            feedback: Feedback::default(),
            outputs: Vec::new(),
            views: Vec::new(),
            monitors,
            targets: BTreeSet::new(),
            targets_touched: false,
            inspected: HashMap::new(),
            monitor_pointer_inspects: HashMap::new(),
            inspecting: None,
            pending: HashMap::new(),
            pending_status: HashMap::new(),
            manager_edits: ManagerEditQueue::default(),
            applying: false,
            props: Vec::new(),
            typing: None,
            assigned_details: None,
            last_preview: None,
            sound: sound_ui::SoundUi::default(),
            monitor_index: 0,
            form: wlr_gui::precondition::Form::default(),
            fit_memory: wlr_gui::fit::Memory::default(),
            lead_refresh_mhz: None,
            settings_busy: false,
            demo: options.demo,
            demo_timer: Timer::default(),
            wizard: None,
            wizard_apply: None,
            wizard_picks: Vec::new(),
            wizard_checking: HashSet::new(),
            wizard_shown: false,
            wizard_demo_pick: false,
            monitor_actions: Gate::default(),
            forget_confirm: ForgetConfirm::default(),
            forget_status_timer: Timer::default(),
            rate: rate_ui::RateUi::default(),
            knobs: knobs_ui::KnobsUi::default(),
            toast_stack: toasts::Stack::new(MAX_TOASTS),
            toasts,
        };
        let app = Rc::new(RefCell::new(app));
        APP.with(|cell| *cell.borrow_mut() = Some(app.clone()));

        {
            let mut app = app.borrow_mut();
            app.thumbs = Some(ThumbPool::start(
                2,
                wlr_gui::thumbs::ThumbCache::new(
                    cache_dir.map(|dir| dir.join("thumbs")),
                    CARD_THUMB_PX,
                ),
                |ready: ThumbReady| post(move |app| app.on_thumb(ready)),
            )?);
            app.hover_player = Some(Player::start(
                "wlr-gui-hover",
                CARD_THUMB_PX,
                |frame: FrameReady| {
                    post(move |app| app.on_frame(Slot::Hover, frame));
                },
            )?);
            app.selected_player = Some(Player::start(
                "wlr-gui-preview",
                PREVIEW_PX,
                |frame: FrameReady| {
                    post(move |app| app.on_frame(Slot::Selected, frame));
                },
            )?);
            app.link = Some(ManagerLink::start(
                options.socket,
                concat!("wallarium-picker/", env!("CARGO_PKG_VERSION")),
                |event| post(move |app| app.on_link(event)),
            )?);
        }
        wire_callbacks(window);
        onboarding_ui::wire(window);
        a11y_ui::wire(window);
        app.borrow().apply_appearance();
        app.borrow_mut().keep_settings();
        app.borrow_mut().say_lost_settings();
        knobs_ui::wire(window);
        App::start_scan(&app.borrow());
        Ok(())
    }

    fn window(&self) -> Option<AppWindow> {
        self.window.upgrade()
    }

    fn backend<R>(&self, f: impl FnOnce(&Backend<'_>) -> R) -> Option<R> {
        self.window().map(|window| f(&window.global::<Backend>()))
    }

    // ----- Catalog ---------------------------------------------------------------

    fn start_scan(&self) {
        self.backend(|b| b.set_scanning(true));
        let prefs = self.prefs.clone();
        let cache_dir = self.cache_dir.clone();
        let spawned = std::thread::Builder::new()
            .name("wlr-gui-scan".into())
            .spawn(move || {
                let home = wlr_gui::paths::home();
                let library = library::read(&prefs, home.as_deref(), cache_dir.as_deref());
                post(move |app| app.on_scanned(library));
            });
        if spawned.is_err() {
            self.backend(|b| b.set_scanning(false));
            post(|app| {
                app.catalog_scanned = true;
                app.try_launch_apply();
            });
        }
    }

    fn on_scanned(&mut self, library: Library) {
        let Library { steam, entries } = library;
        self.catalog_scanned = true;
        let previous_selection = self
            .selected
            .and_then(|i| self.entries.get(i))
            .map(|e| e.dir.clone());
        self.steam = steam;
        self.entries = entries;
        self.images.clear();
        self.compat = self
            .entries
            .iter()
            .map(|entry| self.current_compat(entry))
            .collect();
        self.tags = query::tag_counts(&self.entries)
            .into_iter()
            .take(40)
            .map(|(tag, _)| tag)
            .collect();
        let all_tags = self.backend(|b| b.get_all_tags_label()).unwrap_or_default();
        let tag_labels: Vec<SharedString> = std::iter::once(all_tags)
            .chain(self.tags.iter().map(|t| SharedString::from(t.as_str())))
            .collect();
        let total = self.entries.len();
        self.backend(|b| {
            b.set_tags(view::strings(tag_labels));
            b.set_tag_filter(0);
            b.set_total(i32::try_from(total).unwrap_or(i32::MAX));
            b.set_scanning(false);
        });
        self.refresh_library_state();
        self.selected =
            previous_selection.and_then(|dir| self.entries.iter().position(|e| e.dir == dir));
        self.refresh_sources();
        self.refilter();
        self.open_catalog_demo();
        self.queue_thumbnails();
        self.select_pending();
        self.refresh_monitors();
        self.try_launch_apply();
        self.start_prefetch();
        self.open_wizard_after_scan();
    }

    /// Selects the wallpaper named by `--select` (the first visible one whose
    /// title contains the text, folded as in the search) and scrolls the grid to it.
    fn select_pending(&mut self) {
        let Some(text) = self.pending_select.take() else {
            return;
        };
        // Folded like the search: "Winter Comfy" finds "Winter Сomfy".
        let text = search::normalize(&text);
        let Some(row) = self
            .rows
            .iter()
            .position(|&i| search::normalize(&self.entries[i].meta.title).contains(&text))
        else {
            return;
        };
        self.select_row(row);
        self.reveal_selection();
    }

    fn reveal_selection(&self) {
        // Wait for the grid to be laid out before scrolling to the card.
        let window = self.window.clone();
        Timer::single_shot(Duration::from_millis(1200), move || {
            if let Some(window) = window.upgrade() {
                window.invoke_reveal_selected();
            }
        });
    }

    fn current_compat(&self, entry: &CatalogEntry) -> Compat {
        match compat::static_verdict(entry) {
            Compat::Unknown => self
                .status
                .as_ref()
                .and_then(|status| compat::installation_verdict(entry, &status.installation.web))
                .or_else(|| self.verdicts.get(entry).cloned())
                .unwrap_or(Compat::Unknown),
            definite => definite,
        }
    }

    /// Recomputes every verdict after its sources changed.
    fn refresh_compat(&mut self) {
        let fresh: Vec<Compat> = self
            .entries
            .iter()
            .map(|entry| self.current_compat(entry))
            .collect();
        if fresh != self.compat {
            self.compat = fresh;
            self.refilter();
        }
    }

    /// Whether `assignment` is a Web wallpaper and the browser package is missing.
    fn needs_browser_package(&self, assignment: &Assignment) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| compat::needs_browser_package(&status.installation.web))
            && self.entries.iter().any(|entry| {
                entry.dir == assignment.project && scan::engine_kind(entry) == ProjectType::Web
            })
    }

    fn refresh_sources(&self) {
        let mut rows: Vec<SourceRow> = Vec::new();
        let listed =
            self.steam
                .sources
                .iter()
                .cloned()
                .chain(self.prefs.library_folders.iter().map(|path| Source {
                    kind: SourceKind::UserFolder,
                    path: path.clone(),
                }));
        for source in listed {
            let enabled =
                source.kind == SourceKind::UserFolder || self.prefs.source_enabled(&source.path);
            let count = self
                .entries
                .iter()
                .filter(|entry| entry.dir.starts_with(&source.path))
                .count();
            rows.push(SourceRow {
                kind: match source.kind {
                    SourceKind::Workshop => 0,
                    SourceKind::MyProjects => 1,
                    SourceKind::UserFolder => 2,
                },
                path: source.path.display().to_string().into(),
                label: wlr_gui::paths::shown(&source.path, self.home.as_deref()).into(),
                count: i32::try_from(count).unwrap_or(i32::MAX),
                missing: !source.path.exists(),
                enabled,
            });
        }
        self.backend(|b| b.set_sources(ModelRc::new(VecModel::from(rows))));
    }

    fn query(&self) -> Query {
        let Some(window) = self.window() else {
            return Query::default();
        };
        let b = window.global::<Backend>();
        Query {
            text: b.get_query().to_string(),
            kind: match b.get_kind_filter() {
                1 => KindFilter::Scene,
                2 => KindFilter::Video,
                3 => KindFilter::Web,
                4 => KindFilter::Other,
                _ => KindFilter::All,
            },
            tag: usize::try_from(b.get_tag_filter())
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| self.tags.get(i).cloned()),
            rating: match b.get_rating_filter() {
                1 => RatingFilter::HideMature,
                2 => RatingFilter::EveryoneOnly,
                _ => RatingFilter::All,
            },
            support: if b.get_hide_unsupported() {
                SupportFilter::HideUnsupported
            } else {
                SupportFilter::All
            },
            sort: match b.get_sort() {
                1 => Sort::Recent,
                2 => Sort::Kind,
                _ => Sort::Title,
            },
        }
    }

    /// The search text changed: the grid follows after [`QUERY_DEBOUNCE`]
    /// (one refilter per typing burst), an emptied field at once.
    fn query_edited(&mut self) {
        if self.backend(|b| b.get_query().is_empty()).unwrap_or(true) {
            self.query_timer.stop();
            self.refilter();
            self.queue_thumbnails();
            return;
        }
        self.query_timer
            .start(TimerMode::SingleShot, QUERY_DEBOUNCE, || {
                with_app(|app| {
                    app.refilter();
                    app.queue_thumbnails();
                });
            });
    }

    /// Applies a pending search now (Enter or arrow down in the field).
    fn query_flush(&mut self) {
        if self.query_timer.running() {
            self.query_timer.stop();
            self.refilter();
            self.queue_thumbnails();
        }
    }

    fn refilter(&mut self) {
        let query = self.query();
        let compat = &self.compat;
        self.rows = query::select(&self.entries, |i| compat[i].clone(), &query);
        self.search_words = search::words(&query.text);
        let active = self.active_outputs();
        let cards: Vec<CardData> = self.rows.iter().map(|&i| self.card(i, &active)).collect();
        let grid = self.cards.replace(cards);
        let row = self
            .selected
            .and_then(|sel| self.rows.iter().position(|&i| i == sel));
        self.backend(|b| {
            b.set_card_grid(grid);
            b.set_selected_row(row.and_then(|r| i32::try_from(r).ok()).unwrap_or(-1));
            b.set_hover_row(-1);
            b.set_hover_frame_ready(false);
        });
        self.hover = None;
    }

    fn resize_card_grid(&mut self) {
        if let Some(columns) = self.backend(|b| b.get_requested_grid_columns())
            && columns != self.cards.columns
        {
            let grid = self.cards.rebuild_grid(columns);
            self.backend(|b| b.set_card_grid(grid));
        }
    }

    fn card(&self, entry_index: usize, active: &HashMap<PathBuf, Vec<String>>) -> CardData {
        let entry = &self.entries[entry_index];
        let compat = &self.compat[entry_index];
        let (reason_code, note) = view::compat_note(compat);
        let image = self.images.get(&entry_index);
        let title = entry.meta.title.as_str();
        let (title_pre, title_hit, title_post) = match search::title_hit(title, &self.search_words)
        {
            Some(hit) => (&title[..hit.start], &title[hit.clone()], &title[hit.end..]),
            None => ("", "", ""),
        };
        let match_note = match search::other_hit(query::search_fields(entry), &self.search_words) {
            Some(search::Hit::Tag(tag)) => {
                let label = self
                    .backend(|b| b.get_match_tag_label())
                    .unwrap_or_default();
                format!("{label}: {tag}")
            }
            Some(search::Hit::Id) => self
                .backend(|b| b.get_match_id_label().to_string())
                .unwrap_or_default(),
            None => String::new(),
        };
        CardData {
            title_pre: title_pre.into(),
            title_hit: title_hit.into(),
            title_post: title_post.into(),
            match_note: match_note.into(),
            title: title.into(),
            kind: view::kind_code(entry.meta.kind),
            still: image.cloned().unwrap_or_default(),
            loaded: image.is_some() || entry.meta.preview.is_none(),
            animated: entry.animated_preview(),
            compat: view::compat_code(compat),
            reason_code,
            compat_note: note.into(),
            active_on: active
                .get(&entry.dir)
                .map(|outputs| outputs.join(", "))
                .unwrap_or_default()
                .into(),
        }
    }

    fn update_card(&self, entry_index: usize) {
        if let Some(row) = self.rows.iter().position(|&i| i == entry_index) {
            let card = self.card(entry_index, &self.active_outputs());
            self.cards.set_row_data(row, card);
        }
    }

    fn queue_thumbnails(&self) {
        let jobs: Vec<(usize, PathBuf)> = self
            .rows
            .iter()
            .copied()
            .chain(0..self.entries.len())
            .filter(|i| !self.images.contains_key(i))
            .filter_map(|i| Some((i, self.entries.get(i)?.meta.preview.clone()?)))
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let jobs: Vec<(usize, PathBuf)> =
            jobs.into_iter().filter(|(i, _)| seen.insert(*i)).collect();
        if let Some(pool) = &self.thumbs {
            pool.replace(jobs);
        }
    }

    fn on_thumb(&mut self, ready: ThumbReady) {
        let image = ready.pixels.map(media::image).unwrap_or_default();
        self.images.insert(ready.entry, image);
        self.update_card(ready.entry);
        if self.wizard_picks.contains(&ready.entry) {
            self.refresh_picks();
        }
        if self.selected == Some(ready.entry) {
            self.refresh_details();
        }
        if self.views.iter().any(|v| {
            v.desired().is_some_and(|a| {
                self.entries
                    .get(ready.entry)
                    .is_some_and(|e| e.dir == assign::shown_dir(a))
            })
        }) {
            self.refresh_monitors();
        }
    }

    // ----- Selection, hover and previews ------------------------------------------

    pub fn select_row(&mut self, row: usize) {
        let Some(&entry_index) = self.rows.get(row) else {
            return;
        };
        self.select_entry(entry_index, Some(row));
    }

    fn select_entry(&mut self, entry_index: usize, row: Option<usize>) {
        let changed = self.selected != Some(entry_index);
        self.selected = Some(entry_index);
        self.backend(|b| b.set_selected_row(row.and_then(|r| i32::try_from(r).ok()).unwrap_or(-1)));
        if !changed {
            return;
        }
        self.sync_selected_player();
        // Rows come only from the manager's schema (decision `gui/properties-from-inspect-schema`); until
        // `inspect` answers the panel says why it is empty.
        self.props.clear();
        self.typing = None;
        self.inspect_selected();
        self.refresh_details();
        self.refresh_monitors();
    }

    fn inspect_job(&self, entry: &CatalogEntry) -> InspectJob {
        InspectJob {
            project: entry.dir.clone(),
            dependencies: scan::dependencies_of(entry),
            assets: self.assets(),
            output: None,
        }
    }

    fn inspect_selected(&mut self) {
        let Some(entry) = self.selected.and_then(|i| self.entries.get(i)) else {
            self.assigned_details = None;
            self.inspecting = None;
            return;
        };
        if let Some(assignment) = inspected_assignment(&self.views, &entry.dir) {
            if let Some(link) = self.link.as_ref().filter(|_| self.online)
                && self
                    .assigned_details
                    .as_ref()
                    .is_none_or(|details| !details.matches(&entry.dir, assignment))
            {
                let job = assigned_inspect_job(&entry.dir, assignment);
                let same_preset = self.assigned_details.as_ref().is_some_and(|details| {
                    details.project == entry.dir
                        && details.assignment.output == assignment.output
                        && details.assignment.preset == assignment.preset
                });
                if !same_preset {
                    self.props.clear();
                }
                // inspect_now replaces a queued output inspection. Retry any
                // monitor inspection it displaced when the catalog reply arrives.
                self.monitor_pointer_inspects.retain(|_, details| {
                    !matches!(details.inspection, EffectiveInspect::Loading(_))
                });
                self.assigned_details = Some(AssignedDetails {
                    project: entry.dir.clone(),
                    assignment: assignment.clone(),
                    inspection: EffectiveInspect::Loading(link.inspect_now(job)),
                });
            }
            self.inspecting = None;
            return;
        }
        if self.assigned_details.take().is_some() {
            self.props.clear();
        }
        if let Some(inspect) = self.inspected.get(&entry.dir) {
            self.props = properties::from_schemas(&inspect.properties);
            self.inspecting = None;
            return;
        }
        if !self.online
            || self.status.is_none()
            || matches!(
                entry.meta.kind,
                ProjectType::Application | ProjectType::Unknown
            )
        {
            self.inspecting = None;
            return;
        }
        let job = self.inspect_job(entry);
        self.inspecting = Some(job.project.clone());
        if let Some(link) = &self.link {
            link.inspect_now(job);
        }
    }

    /// The selected assignment may change while the catalog remains open.
    fn sync_selected_inspect(&mut self) {
        let current = self
            .selected
            .and_then(|i| self.entries.get(i))
            .and_then(|entry| {
                inspected_assignment(&self.views, &entry.dir)
                    .map(|assignment| (&entry.dir, assignment))
            });
        let changed = match (current, &self.assigned_details) {
            (Some((project, assignment)), Some(previous)) => !previous.matches(project, assignment),
            (None, None) => false,
            _ => true,
        };
        if self.online && changed {
            self.inspect_selected();
        }
    }

    fn selected_inspection(&self, project: &Path) -> Option<&Inspect> {
        match &self.assigned_details {
            Some(details) if details.project == project => details.ready(),
            _ => self.inspected.get(project),
        }
    }

    pub fn hover_changed(&mut self, row: i32, inside: bool) {
        let entry = usize::try_from(row)
            .ok()
            .and_then(|r| self.rows.get(r).copied());
        if inside {
            self.hover = entry;
            self.backend(|b| {
                b.set_hover_row(row);
                b.set_hover_frame_ready(false);
            });
            if let Some(player) = &self.hover_player {
                player.stop();
            }
            let Some(entry) = entry.filter(|&e| self.entries[e].animated_preview()) else {
                return;
            };
            let Some(path) = self.entries[entry].meta.preview.clone() else {
                return;
            };
            self.hover_timer
                .start(TimerMode::SingleShot, media::HOVER_DELAY, move || {
                    let path = path.clone();
                    with_app(move |app| {
                        if app.hover == Some(entry)
                            && let Some(player) = &app.hover_player
                        {
                            player.play(path);
                        }
                    });
                });
        } else if self.hover == entry {
            self.hover = None;
            self.hover_timer.stop();
            if let Some(player) = &self.hover_player {
                player.stop();
            }
            self.backend(|b| {
                b.set_hover_row(-1);
                b.set_hover_frame_ready(false);
            });
        }
    }

    fn on_frame(&mut self, slot: Slot, frame: FrameReady) {
        let player = match slot {
            Slot::Hover => self.hover_player.as_ref(),
            Slot::Selected => self.selected_player.as_ref(),
        };
        if player.is_none_or(|p| p.generation() != frame.generation) {
            return;
        }
        let image = media::image(frame.pixels);
        self.backend(|b| match slot {
            Slot::Hover => {
                b.set_hover_frame(image);
                b.set_hover_frame_ready(true);
            }
            Slot::Selected => {
                b.set_selected_frame(image);
                b.set_selected_frame_ready(true);
            }
        });
    }

    // ----- Details panel --------------------------------------------------------

    fn active_outputs(&self) -> HashMap<PathBuf, Vec<String>> {
        let mut map: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for view in &self.views {
            if let Some(assignment) = view.desired() {
                map.entry(assign::shown_dir(assignment).to_owned())
                    .or_default()
                    .push(view.name.clone());
            }
        }
        map
    }

    fn refresh_details(&self) {
        let Some(entry_index) = self.selected else {
            self.backend(|b| b.set_details(DetailsData::default()));
            return;
        };
        let entry = &self.entries[entry_index];
        let compat = &self.compat[entry_index];
        let (unsupported_code, unsupported_detail) = view::unsupported_detail(compat);
        let reasons = match compat {
            Compat::Partial { reasons } => reasons.clone(),
            _ => Vec::new(),
        };
        let active = self.active_outputs();
        let inspecting = self.inspecting.as_ref() == Some(&entry.dir)
            || self.assigned_details.as_ref().is_some_and(|details| {
                details.project == entry.dir
                    && matches!(details.inspection, EffectiveInspect::Loading(_))
            });
        let details = DetailsData {
            has: true,
            title: entry.meta.title.as_str().into(),
            kind: view::kind_code(entry.meta.kind),
            rating: view::rating_code(entry.meta.rating),
            tags_line: entry
                .meta
                .tags
                .iter()
                .take(MAX_DETAIL_TAGS)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" · ")
                .into(),
            description: entry.meta.description.as_str().into(),
            workshop_id: entry.workshop_id().unwrap_or_default().into(),
            source: view::source_code(entry.source),
            dir: entry.dir.display().to_string().into(),
            dir_label: wlr_gui::paths::shown(&entry.dir, self.home.as_deref()).into(),
            still: self.images.get(&entry_index).cloned().unwrap_or_default(),
            animated: entry.animated_preview(),
            compat: view::compat_code(compat),
            compat_reasons: view::strings(reasons),
            unsupported_code,
            unsupported_detail: unsupported_detail.into(),
            inspecting,
            active_on: active
                .get(&entry.dir)
                .map(|o| o.join(", "))
                .unwrap_or_default()
                .into(),
        };
        let targets = self.property_targets();
        let assignments: Vec<_> = self
            .views
            .iter()
            .filter(|v| targets.iter().any(|t| t.output() == v.name.as_str()))
            .filter_map(OutputView::desired)
            .collect();
        let resettable = prop_reset::resettable_names(&self.props, &assignments);
        let rows: Vec<crate::PropRow> = {
            let values = properties::values_by_name(&self.props);
            self.props
                .iter()
                .filter(|p| properties::is_visible(p, &values))
                .map(|p| view::prop_row(p, resettable.contains(&p.name)))
                .collect()
        };
        let props_mode = if !self.online {
            2
        } else if targets.is_empty() {
            1
        } else {
            0
        };
        let inspect = self.selected_inspection(&entry.dir);
        let props_state = properties::PropsState::of(
            inspect.is_some(),
            inspecting,
            self.online,
            !matches!(
                entry.meta.kind,
                ProjectType::Application | ProjectType::Unknown
            ),
        )
        .code();
        let presets = self.presets_for(entry_index);
        let current_preset = self
            .views
            .iter()
            .filter_map(OutputView::desired)
            .find(|a| a.project == entry.dir)
            .and_then(|a| a.preset.clone());
        let preset_selected = current_preset
            .and_then(|path| presets.iter().position(|&i| self.entries[i].dir == path))
            .map_or(0, |i| i + 1);
        let no_preset = self
            .backend(|b| b.get_no_preset_label())
            .unwrap_or_default();
        let preset_labels: Vec<SharedString> = if presets.is_empty() {
            Vec::new()
        } else {
            std::iter::once(no_preset)
                .chain(
                    presets
                        .iter()
                        .map(|&i| SharedString::from(self.entries[i].meta.title.as_str())),
                )
                .collect()
        };
        let preset_target = self.preset_targets(entry_index);
        let preview_spreads = wlr_gui::process::preview_spreads(
            self.status.as_ref(),
            &targets
                .iter()
                .map(|t| t.output().to_owned())
                .collect::<Vec<_>>(),
        );
        let (playback_mode, playback_note) = match inspect.map(|i| &i.capabilities.playback_rate) {
            Some(PlaybackRateSupport::Unsupported { reason, .. }) => (1, reason.clone()),
            // Set on the monitors page («Speed of effects», rate_ui).
            _ => (0, String::new()),
        };
        self.backend(|b| {
            b.set_details(details);
            // New rows build the fields anew: not under the user's hands.
            if self.typing.is_none() {
                b.set_props(ModelRc::new(VecModel::from(rows)));
            }
            b.set_props_mode(props_mode);
            b.set_props_resettable(!resettable.is_empty());
            b.set_preview_spreads(preview_spreads);
            b.set_props_state(props_state);
            b.set_presets(view::strings(preset_labels));
            b.set_preset_selected(i32::try_from(preset_selected).unwrap_or(0));
            b.set_preset_editable(self.online && !preset_target.is_empty());
            b.set_playback_mode(playback_mode);
            b.set_playback_note(playback_note.into());
        });
        self.refresh_sound();
        self.refresh_apply_state();
    }

    /// Installed presets of the wallpaper `entry_index` (preset projects whose
    /// dependency is its Workshop id), by title.
    fn presets_for(&self, entry_index: usize) -> Vec<usize> {
        let entry = &self.entries[entry_index];
        let Some(id) = entry.workshop_id() else {
            return Vec::new();
        };
        let mut presets: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.meta.kind == ProjectType::Preset && e.meta.dependency.as_deref() == Some(id)
            })
            .map(|(i, _)| i)
            .collect();
        presets.sort_by_key(|&i| self.entries[i].meta.title.to_lowercase());
        presets
    }

    /// Outputs whose assignment uses `entry_index` as the base project.
    fn preset_targets(&self, entry_index: usize) -> Vec<Target> {
        let dir = &self.entries[entry_index].dir;
        let mut targets: Vec<Target> = Vec::new();
        for view in &self.views {
            if view.desired().is_some_and(|a| &a.project == dir) {
                targets.push(Target::Output(view.name.clone()));
            }
        }
        targets
    }

    /// Outputs currently showing the selected wallpaper.
    fn property_targets(&self) -> Vec<Target> {
        let Some(entry) = self.selected.and_then(|i| self.entries.get(i)) else {
            return Vec::new();
        };
        let mut targets: Vec<Target> = Vec::new();
        for view in &self.views {
            if view
                .desired()
                .is_some_and(|a| is_assigned_project(a, &entry.dir))
            {
                targets.push(Target::Output(view.name.clone()));
            }
        }
        targets
    }

    fn refresh_apply_state(&self) {
        let compat = self.selected.map(|i| &self.compat[i]);
        let selected_names: Vec<&str> = self
            .views
            .iter()
            .filter(|v| self.targets.contains(&v.name))
            .map(|v| v.name.as_str())
            .collect();
        let count = selected_names.len();
        let block = apply_block_reason(
            self.online,
            self.status.is_some(),
            self.views.is_empty(),
            count,
            compat,
            self.applying,
        );
        self.backend(|b| {
            b.set_apply_block(block);
            b.set_selected_monitor_count(i32::try_from(count).unwrap_or(0));
            b.set_selected_monitor_names(selected_names.join(", ").into());
        });
    }

    fn refresh_applying(&mut self) {
        let applying = is_applying(&self.pending, &self.feedback);
        if self.applying != applying {
            self.applying = applying;
            self.refresh_apply_state();
        }
    }

    // ----- Monitors ---------------------------------------------------------------

    fn refresh_monitors(&mut self) {
        self.views = model::merge(&self.outputs, self.status.as_ref());
        let names: BTreeSet<String> = self.views.iter().map(|v| v.name.clone()).collect();
        self.targets.retain(|t| names.contains(t));
        if self.all_monitors
            && !self.targets_touched
            && self.views.iter().any(OutputView::is_connected)
        {
            self.targets = self
                .views
                .iter()
                .filter(|v| v.is_connected())
                .map(|v| v.name.clone())
                .collect();
            self.targets_touched = true;
        }
        // Keep the current monitor selected through a hotplug so its panel
        // can show the disconnected actions and settings.
        if self.targets.is_empty()
            && let Some(view) = self.views.iter().find(|v| v.is_connected())
        {
            self.targets.insert(view.name.clone());
        }
        // The map shows the connected monitors; a disconnected one is only
        // in the list.
        let infos: Vec<Option<OutputInfo>> = self.views.iter().map(OutputView::map_info).collect();
        let rects = layout::connected_map(&infos, MAP_WIDTH, MAP_HEIGHT, 16.0);
        let colors = wlr_gui::knobs::colors(self.views.iter().map(|v| v.name.as_str()));
        let monitors: Vec<MonitorData> = self
            .views
            .iter()
            .zip(rects.iter().copied())
            .enumerate()
            .map(|(row_index, (v, rect))| {
                let rejection = rejected::for_output(self.status.as_ref(), &v.name, &self.accepted);
                let rejected_title = rejection.as_ref().and_then(|r| {
                    self.entries
                        .iter()
                        .find(|e| e.dir == r.catalog_dir())
                        .or_else(|| self.entries.iter().find(|e| e.dir == r.project))
                        .map(|e| e.meta.title.as_str())
                });
                let wallpaper = v.desired().and_then(|a| {
                    let index = self
                        .entries
                        .iter()
                        .position(|e| e.dir == assign::shown_dir(a))?;
                    Some((
                        &self.entries[index],
                        self.images.get(&index).cloned().unwrap_or_default(),
                    ))
                });
                let mut row = view::monitor(
                    v,
                    rect,
                    view::MonitorMarks {
                        selected: self.targets.contains(&v.name),
                        rejected: rejection.as_ref().map(|r| (r, rejected_title)),
                        needs_browser: v
                            .desired()
                            .is_some_and(|assignment| self.needs_browser_package(assignment)),
                        color: colors.get(&v.name).copied().unwrap_or(0),
                    },
                    wallpaper,
                );
                view::reuse_desktop_notices(&self.monitors, row_index, &mut row);
                row
            })
            .collect();
        let activity = model::Activity::of(self.status.as_ref().map_or(&[], |s| &s.outputs));
        // The panel's lead: the first checked monitor with a wallpaper, else
        // the first checked one.
        let checked_at = |with_wallpaper: bool| {
            self.views.iter().position(|v| {
                self.targets.contains(&v.name) && (!with_wallpaper || v.desired().is_some())
            })
        };
        self.monitor_index = checked_at(true).or_else(|| checked_at(false)).unwrap_or(0);
        let checked = self.checked();
        let checked_title = match checked.as_slice() {
            [one] => one.clone(),
            many => i18n::monitors(many.len()),
        };
        let process_line = wlr_gui::process::line(self.status.as_ref(), &checked);
        let can_forget = !checked.is_empty()
            && checked.iter().all(|name| {
                self.views
                    .iter()
                    .any(|v| &v.name == name && !v.is_connected())
            });
        let wallpapers: Vec<(String, String)> = checked
            .iter()
            .filter_map(|name| {
                let view = self.views.iter().find(|v| &v.name == name)?;
                let dir = assign::shown_dir(view.desired()?);
                let title = self
                    .entries
                    .iter()
                    .find(|e| e.dir == dir)
                    .map(|e| e.meta.title.clone())
                    .unwrap_or_else(|| {
                        dir.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    });
                Some((name.clone(), title))
            })
            .collect();
        let mixed_wallpaper = wallpapers.windows(2).any(|w| w[0].1 != w[1].1);
        let wallpaper_values = wallpapers
            .iter()
            .map(|(name, title)| format!("{name}: {title}"))
            .collect::<Vec<_>>()
            .join(" · ");
        let current = monitors
            .get(self.monitor_index)
            .cloned()
            .unwrap_or_default();
        let desktop_policy = self
            .status
            .as_ref()
            .map_or(0, |s| i32::from(s.desktop_policy.mode == DesktopMode::Auto));
        view::sync_rows(&self.monitors, monitors);
        self.backend(|b| {
            b.set_monitor(current);
            b.set_monitor_index(i32::try_from(self.monitor_index).unwrap_or(0));
            b.set_checked_count(i32::try_from(checked.len()).unwrap_or(0));
            b.set_checked_title(checked_title.into());
            b.set_checked_names(checked.join(", ").into());
            b.set_process_line(process_line.into());
            b.set_can_forget(can_forget);
            b.set_mixed_wallpaper(mixed_wallpaper);
            b.set_mixed_wallpaper_values(wallpaper_values.into());
            b.set_any_assignment(activity.assigned > 0);
            b.set_all_paused(activity.all_paused);
            b.set_can_pause_all(activity.can_pause());
            b.set_can_stop_all(activity.live() > 0);
            b.set_can_start_all(activity.stopped > 0);
            b.set_can_recover_all(activity.can_recover());
            b.set_can_start_failed(!activity.failed_stopped.is_empty());
            b.set_showing_count(i32::try_from(activity.showing).unwrap_or(i32::MAX));
            b.set_headline(view::headline_code(activity.headline()));
            b.set_present_count(i32::try_from(activity.present()).unwrap_or(i32::MAX));
            b.set_waiting_names(activity.waiting.join(", ").into());
            b.set_desktop_policy(desktop_policy);
        });
        sync_monitor_actions(
            &self.window,
            &self.forget_confirm,
            &self.monitor_actions,
            &checked,
        );
        self.refresh_manager_settings();
        self.load_monitor_settings(false);
        self.sync_selected_inspect();
        // Cards show where each wallpaper is active.
        let active = self.active_outputs();
        for (row, &entry_index) in self.rows.iter().enumerate() {
            let active_on: SharedString = active
                .get(&self.entries[entry_index].dir)
                .map(|o| o.join(", "))
                .unwrap_or_default()
                .into();
            if let Some(mut card) = self.cards.flat.row_data(row)
                && card.active_on != active_on
            {
                card.active_on = active_on;
                self.cards.set_row_data(row, card);
            }
        }
        self.refresh_apply_state();
    }

    fn current_view(&self) -> Option<&OutputView> {
        self.views
            .get(self.monitor_index)
            .filter(|v| self.targets.contains(&v.name))
    }

    /// The checked monitors in list order: what the monitor panel sets up.
    fn checked(&self) -> Vec<String> {
        self.views
            .iter()
            .filter(|v| self.targets.contains(&v.name))
            .map(|v| v.name.clone())
            .collect()
    }

    /// Opens the catalog state of [`Options::demo`] once the library is scanned.
    fn open_catalog_demo(&mut self) {
        let demo = self.demo.as_deref().and_then(|demo| demo.split_once('='));
        match demo {
            Some(("query", text)) => {
                let text = SharedString::from(text);
                self.demo = None;
                self.backend(|b| b.set_query(text));
                self.refilter();
            }
            // Switches the language as the settings switch does, after start.
            Some(("language", index)) => {
                let index: i32 = index.parse().unwrap_or(0);
                self.demo = None;
                self.backend(|b| b.set_language_choice(index));
                self.language_chosen(index);
            }
            Some(("wizard", step)) => {
                let step = step.parse().ok().and_then(onboarding::Step::from_index);
                self.demo = None;
                self.demo_wizard(step.unwrap_or(onboarding::Step::Library));
            }
            Some(("scroll", px)) => {
                let px: f32 = px.parse().unwrap_or(8.0);
                self.demo = None;
                let window = self.window.clone();
                self.demo_timer
                    .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                        if let Some(window) = window.upgrade() {
                            window.invoke_demo_scroll(px);
                        }
                    });
            }
            // Wheel input for measurements only (artifacts/gui-perf).
            Some(("wheel", dy)) => {
                use slint::{LogicalPosition, platform::WindowEvent};

                const TICKS_PER_DIRECTION: u32 = 150;
                let dy = dy
                    .parse::<f32>()
                    .ok()
                    .filter(|dy| dy.is_finite())
                    .unwrap_or(60.0);
                self.demo = None;
                let window = self.window.clone();
                // Slint adds the wheel delta to the content offset.
                let mut delta_y = -dy.abs();
                let mut ticks = 0;
                self.demo_timer
                    .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                        let Some(window) = window.upgrade() else {
                            return;
                        };
                        let window = window.window();
                        let size = window.size().to_logical(window.scale_factor());
                        let position = LogicalPosition::new(size.width * 0.3, size.height * 0.6);
                        window.dispatch_event(WindowEvent::PointerMoved { position });
                        window.dispatch_event(WindowEvent::PointerScrolled {
                            position,
                            delta_x: 0.0,
                            delta_y,
                        });
                        ticks += 1;
                        if ticks == TICKS_PER_DIRECTION {
                            ticks = 0;
                            delta_y = -delta_y;
                        }
                    });
            }
            _ => {}
        }
    }

    /// Opens the screenshot state once the monitors are known.
    fn open_demo(&mut self) {
        let catalog = self.demo.as_deref().is_some_and(|demo| {
            ["query=", "scroll=", "wheel=", "language=", "wizard="]
                .iter()
                .any(|prefix| demo.starts_with(prefix))
        });
        if self.views.is_empty() || catalog {
            return;
        }
        let Some(demo) = self.demo.take() else {
            return;
        };
        match demo.split_once('=') {
            // These monitors checked (`check=HDMI-A-1,DP-1`), for screenshots of
            // the panel over several monitors.
            Some(("check", outputs)) => {
                self.targets = outputs.split(',').map(str::to_owned).collect();
                self.targets_touched = true;
                self.backend(|b| b.set_settings_dirty(false));
                self.refresh_monitors();
                self.load_monitor_settings(true);
            }
            Some(("forget", output)) => {
                if self
                    .views
                    .iter()
                    .any(|v| v.name == output && !v.is_connected())
                    && self.forget_confirm.show_sending_for_demo(output).is_some()
                {
                    // The first-run wizard is skipped for this window only.
                    self.wizard_shown = true;
                    self.wizard = None;
                    if let Some(window) = self.window() {
                        window.global::<crate::Onboarding>().set_open(false);
                    }
                    self.show_page(Page::Monitors);
                    self.choose_only(output);
                }
            }
            // `knobs=STATE:A,B`: those monitors checked and the frame-rate
            // knobs frozen in STATE (`knobs_ui::knobs_demo`).
            Some(("knobs", spec)) => {
                let (state, outputs) = spec.split_once(':').unwrap_or((spec, ""));
                self.targets = outputs.split(',').map(str::to_owned).collect();
                self.targets_touched = true;
                self.backend(|b| b.set_settings_dirty(false));
                self.refresh_monitors();
                self.load_monitor_settings(true);
                self.knobs_demo(state);
            }
            _ => eprintln!("wallarium-picker: unknown WLR_GUI_DEMO {demo:?}"),
        }
    }

    /// Loads the edit fields from the chosen monitor (keeps user edits unless `force`).
    fn load_monitor_settings(&mut self, force: bool) {
        self.inspect_monitor_wallpapers();
        self.refresh_pointer_available();
        self.refresh_rate_card();
        let dirty = self.backend(|b| b.get_settings_dirty()).unwrap_or(false);
        let current = self.current_view();
        let current_name = current.map(|v| v.name.clone());
        let settings = current.and_then(|v| v.desired()).map(Settings::of);
        let dir = current
            .and_then(|v| v.desired())
            .map(|a| wlr_gui::paths::shown(assign::shown_dir(a), self.home.as_deref()))
            .unwrap_or_default();
        let has = settings.is_some();
        let lead_mhz = current.and_then(view::monitor_refresh_mhz);
        let applied = current.and_then(OutputView::applied_hz).unwrap_or(0.0);
        let inspect = current
            .and_then(|v| v.desired())
            .and_then(|a| self.inspected.get(&a.project));
        let fit_offer = wlr_gui::fit::offer(
            inspect,
            &settings
                .as_ref()
                .map_or_else(Default::default, |s| s.fit.mode.clone()),
        );
        let is_video = current.and_then(|v| v.desired()).is_some_and(|a| {
            self.entries
                .iter()
                .find(|e| e.dir == a.project)
                .map(|e| e.meta.kind == ProjectType::Video)
                .or_else(|| {
                    self.inspected
                        .get(&a.project)
                        .map(|i| i.kind == wlr_control::protocol::ProjectKind::Video)
                })
                .unwrap_or(false)
        });
        self.backend(|b| {
            b.set_monitor_has_assignment(has);
            b.set_monitor_is_video(is_video);
            b.set_monitor_wallpaper_dir(dir.into());
            b.set_fit_visible(fit_offer.visible);
            b.set_fit_cover(fit_offer.cover);
            b.set_fit_contain(fit_offer.contain);
            b.set_fit_stretch(fit_offer.stretch);
            b.set_applied_hz(applied as f32);
        });
        self.lead_refresh_mhz = lead_mhz;
        self.refresh_expected();
        // An older status may arrive before a knob request updates the assignment.
        let knob_pending = self.pending.values().any(|pending| {
            pending.disconnected.is_none() && matches!(
                (&pending.action, &pending.watch),
                (Pending::Knob { .. }, Some((_, sent)))
                    if sent.outputs().any(|output| self.form.own().iter().any(|(name, _)| name == output))
            )
        });
        let checked = self.checked();
        let reset_mixed_slots = force || !has || !self.form.is_for(&checked);
        if reset_mixed_slots {
            self.reset_knob_mixed_lines();
        }
        if self
            .form
            .keeps_edits_for(&checked, dirty || knob_pending, force, settings.is_some())
        {
            self.refresh_settings_reconfiguring();
            self.refresh_knobs();
            return;
        }
        match current_name {
            Some(_) => self.form.fill(self.status.as_ref(), &checked),
            None => self.form.clear(),
        }
        self.fill_fields(reset_mixed_slots);
    }

    fn refresh_pointer_available(&mut self) {
        let checked = || self.views.iter().filter(|v| self.targets.contains(&v.name));
        let inspection_of = |assignment: &Assignment| {
            self.monitor_pointer_inspects
                .get(&assignment.output)
                .filter(|details| details.matches(&assignment.project, assignment))
        };
        let available = self.current_view().is_some()
            && checked().all(|view| {
                capability::pointer_available(
                    view.desired()
                        .and_then(inspection_of)
                        .and_then(AssignedDetails::ready),
                )
            });
        self.backend(|b| b.set_pointer_available(available));

        // Resolved properties (including a preset) can change pointer support.
        // Ask by output, one at a time because inspect_now keeps the latest job.
        let Some(link) = self.link.as_ref().filter(|_| self.online) else {
            return;
        };
        if self
            .assigned_details
            .iter()
            .chain(self.monitor_pointer_inspects.values())
            .any(|details| matches!(details.inspection, EffectiveInspect::Loading(_)))
        {
            return;
        }
        if let Some(assignment) = checked()
            .filter_map(OutputView::desired)
            .find(|assignment| inspection_of(assignment).is_none())
        {
            let job = assigned_inspect_job(&assignment.project, assignment);
            self.monitor_pointer_inspects.insert(
                assignment.output.clone(),
                AssignedDetails {
                    project: assignment.project.clone(),
                    assignment: assignment.clone(),
                    inspection: EffectiveInspect::Loading(link.inspect_now(job)),
                },
            );
        }
    }

    /// Sets the edit fields to what the form was filled with.
    fn fill_fields(&mut self, reset_mixed_slots: bool) {
        self.refresh_settings_reconfiguring();
        let s = self.form.loaded().cloned().unwrap_or_default();
        let mut f = view::fields_of(&s);
        // A field that differs between the checked monitors picks no value:
        // segments and lists choose none, sliders and switches say «different».
        use wlr_gui::multi_edit::{Field, values_line};
        let mixed = self.form.mixed().clone();
        let own = self.form.own();
        let values = |field: Field, previous: SharedString| {
            if mixed.contains(&field) {
                values_line(field, own).into()
            } else if reset_mixed_slots {
                SharedString::new()
            } else {
                previous
            }
        };
        if mixed.contains(&Field::Presentation) {
            f.presentation = -1;
        }
        if policy_modes_differ(own, |s| &s.occluded) {
            f.occluded.0 = -1;
        }
        if policy_modes_differ(own, |s| &s.fullscreen) {
            f.fullscreen.0 = -1;
        }
        if mixed.contains(&Field::Fit) {
            f.fit.0 = -1;
        }
        let modes_differ = own.windows(2).any(|w| w[0].1.fps_mode != w[1].1.fps_mode);
        self.backend(|b| {
            b.set_mixed_frame(mixed.contains(&Field::FrameRate));
            b.set_mixed_frame_mode(modes_differ);
            b.set_mixed_presentation(mixed.contains(&Field::Presentation));
            b.set_mixed_presentation_values(values(
                Field::Presentation,
                b.get_mixed_presentation_values(),
            ));
            b.set_mixed_pointer(mixed.contains(&Field::Pointer));
            b.set_mixed_pointer_values(values(Field::Pointer, b.get_mixed_pointer_values()));
            b.set_mixed_video(mixed.contains(&Field::VideoColor));
            b.set_mixed_video_values(values(Field::VideoColor, SharedString::new()));
            b.set_mixed_occ(mixed.contains(&Field::Occluded));
            b.set_mixed_occ_values(values(Field::Occluded, b.get_mixed_occ_values()));
            b.set_mixed_fs(mixed.contains(&Field::Fullscreen));
            b.set_mixed_fs_values(values(Field::Fullscreen, b.get_mixed_fs_values()));
            b.set_mixed_fit(mixed.contains(&Field::Fit));
            b.set_mixed_fit_values(values(Field::Fit, b.get_mixed_fit_values()));
            b.set_edit_fps(f.fps);
            b.set_edit_fps_mode(f.fps_mode);
            b.set_edit_divisor(f.divisor);
            b.set_edit_presentation(f.presentation);
            b.set_edit_pointer(f.pointer);
            b.set_edit_video_cpu(f.video_cpu);
            b.set_edit_occ_mode(f.occluded.0);
            b.set_edit_occ_fps(f.occluded.1);
            b.set_edit_fs_mode(f.fullscreen.0);
            b.set_edit_fs_fps(f.fullscreen.1);
            b.set_edit_fit(f.fit.0);
            b.set_settings_dirty(false);
        });
        self.refresh_expected();
        self.refresh_knobs();
    }

    fn refresh_settings_reconfiguring(&self) {
        let reconfiguring = self.form.reconfiguring(&self.views);
        self.backend(|b| b.set_settings_reconfiguring(reconfiguring));
    }

    fn edited_settings(&self) -> Option<Settings> {
        self.backend(|b| {
            view::settings_from_fields(&view::Fields {
                fps: b.get_edit_fps(),
                fps_mode: b.get_edit_fps_mode(),
                divisor: b.get_edit_divisor(),
                presentation: b.get_edit_presentation(),
                pointer: b.get_edit_pointer(),
                video_cpu: b.get_edit_video_cpu(),
                occluded: (b.get_edit_occ_mode(), b.get_edit_occ_fps()),
                fullscreen: (b.get_edit_fs_mode(), b.get_edit_fs_fps()),
                fit: (
                    b.get_edit_fit(),
                    self.form
                        .loaded()
                        .map_or(wlr_control::protocol::Position::CENTER, |s| s.fit.position),
                ),
            })
        })
    }

    /// The prognosis line: what the engine will present with the edited
    /// settings on the monitor (engine arithmetic, `model::expected_fps`).
    fn refresh_expected(&self) {
        let Some(settings) = self.edited_settings() else {
            return;
        };
        let uneven = model::uneven_cap(settings.fps, self.lead_refresh_mhz);
        let expected = model::expected_fps(
            settings.fps_mode.clone(),
            settings.fps,
            u32::from(settings.divisor),
            self.lead_refresh_mhz,
        );
        let lead_hz = self.lead_refresh_mhz.map_or(0.0, |mhz| mhz as f32 / 1000.0);
        self.backend(|b| {
            b.set_edit_expected(expected as f32);
            b.set_edit_expected_refresh(lead_hz);
            b.set_edit_fps_uneven(uneven);
        });
    }

    // ----- Manager link -------------------------------------------------------------

    fn on_link(&mut self, event: LinkEvent) {
        if !current_link_event(self.generation, &event) {
            return;
        }
        match event {
            LinkEvent::Connecting => {
                if !self.online {
                    self.backend(|b| {
                        if b.get_link_state() != 2 {
                            b.set_link_state(0);
                        }
                    });
                }
            }
            LinkEvent::Online { hello, generation } => {
                self.generation = Some(generation);
                self.accepted.clear();
                self.refresh_applying();
                let caps: Vec<&str> = hello.capabilities.iter().map(|c| c.as_str()).collect();
                let server = hello.server;
                self.verdicts.bind_server(&server);
                self.backend(|b| {
                    b.set_link_state(1);
                    b.set_server_name(server.as_str().into());
                    b.set_server_caps(caps.join(", ").into());
                });
                self.online = true;
                if self.was_online {
                    self.toast(1, 19, "", "");
                }
                self.was_online = true;
                // Verdicts may come from another engine build now.
                self.refresh_compat();
                self.inspect_selected();
                self.refresh_details();
                self.refresh_monitors();
                self.request_forget_status();
                self.start_prefetch();
                self.refresh_wizard();
                self.update_picks();
            }
            LinkEvent::Offline(failure) => {
                let kind = wlr_gui::link::Offline::of(&failure).code();
                let was = self.online;
                self.online = false;
                self.generation = None;
                if let Some(apply) = &mut self.pending_apply {
                    apply.inspection = LaunchInspection::Needed;
                }
                self.forget_confirm.link_offline();
                self.forget_status_timer.stop();
                self.sync_monitor_actions();
                self.sound_offline();
                self.typing = None;
                self.status = None;
                #[cfg(target_os = "linux")]
                crate::plasma_ui::status(None);
                self.inspecting = None;
                self.assigned_details = None;
                self.monitor_inspects.clear();
                self.monitor_pointer_inspects.clear();
                let notices = disconnect_requests(&mut self.pending, &mut self.feedback);
                self.pending_status.clear();
                if let Some(loss) = self.manager_edits.disconnected() {
                    self.manager_edit_loss(loss);
                }
                for notice in notices {
                    self.notice(notice);
                }
                self.refresh_applying();
                self.settings_busy = false;
                self.prefetching.clear();
                if let Some(window) = self.window() {
                    let b = window.global::<Backend>();
                    let entered_offline = b.get_link_state() != 2;
                    b.set_offline_kind(kind);
                    b.set_offline_detail(failure.message.as_str().into());
                    b.set_link_state(2);
                    b.set_verdicts_pending(0);
                    b.set_settings_busy(false);
                    if entered_offline {
                        window.global::<ServiceBackend>().invoke_offline();
                    }
                }
                if was {
                    self.refresh_details();
                    self.refresh_monitors();
                } else {
                    self.refresh_apply_state();
                }
                self.wizard_checking.clear();
                self.refresh_wizard();
            }
            LinkEvent::Lagged => self.feedback.lagged(),
            LinkEvent::Status(status) => {
                self.on_status(status, Some(ForgetStatusSource::Subscription));
            }
            LinkEvent::StatusRead { ticket, status, .. } => {
                match self.pending_status.remove(&ticket) {
                    Some(PendingStatus::Apply(batch)) => self.on_pending_status(batch, status),
                    Some(PendingStatus::ManagerEdit(edit)) => {
                        self.on_manager_edit_status(edit, status)
                    }
                    Some(PendingStatus::Forget { requested_at }) => {
                        let updated = status.is_some_and(|status| {
                            self.on_status(status, Some(ForgetStatusSource::Read { requested_at }))
                        });
                        let delay = if updated {
                            Duration::ZERO
                        } else {
                            FORGET_STATUS_RETRY
                        };
                        self.schedule_forget_status(delay);
                    }
                    None => {}
                }
            }
            LinkEvent::Outputs { outputs, .. } => {
                self.outputs = outputs;
                self.refresh_monitors();
                self.refresh_details();
                self.refresh_wizard();
            }
            LinkEvent::Transaction {
                output,
                phase,
                message,
                revision,
                code,
                applied: _,
            } => {
                self.accepted.note(&output, phase, revision);
                let notices = self.feedback.transaction(
                    self.status.as_ref(),
                    apply_truth::Transaction {
                        output: &output,
                        phase,
                        revision,
                        message: message.as_deref(),
                        code,
                    },
                );
                for notice in notices {
                    self.notice(notice);
                }
                self.refresh_applying();
                if phase == TransactionPhase::Committed {
                    self.refresh_monitors();
                }
                self.refresh_wizard();
            }
            LinkEvent::Done { ticket, result, .. } => self.on_done(ticket, result),
            LinkEvent::Inspected {
                ticket: Some(ticket),
                output: Some(output),
                result,
                ..
            } => self.on_target_inspected(&output, ticket, result),
            LinkEvent::Inspected {
                ticket,
                project,
                output: None,
                result,
                ..
            } => {
                self.on_launch_inspected(ticket, &result);
                self.on_inspected(project, result);
            }
            LinkEvent::Inspected { .. } => {}
        }
        self.try_launch_apply();
    }

    fn on_target_inspected(
        &mut self,
        output: &str,
        ticket: Ticket,
        result: Result<Box<Inspect>, Failure>,
    ) {
        if let Some(details) = self.monitor_pointer_inspects.get_mut(output)
            && matches!(details.inspection, EffectiveInspect::Loading(current) if current == ticket)
        {
            details.receive(ticket, result);
            self.refresh_pointer_available();
            return;
        }
        let Some(details) = &mut self.assigned_details else {
            return;
        };
        if !details.receive(ticket, result) {
            return;
        }
        let Some(inspect) = details.ready() else {
            self.refresh_details();
            self.refresh_pointer_available();
            return;
        };
        self.props = properties::from_schemas(&inspect.properties);
        if let Some(index) = self.selected
            && self.compat[index] == Compat::Unknown
        {
            self.compat[index] = Compat::from(&inspect.verdict);
            self.update_card(index);
        }
        self.refresh_details();
        self.refresh_pointer_available();
    }

    fn on_inspected(&mut self, project: PathBuf, result: Result<Box<Inspect>, Failure>) {
        let was_prefetch = self.prefetching.remove(&project);
        let wizard_candidate = self.wizard_checking.remove(&project);
        if self.inspecting.as_ref() == Some(&project) {
            self.inspecting = None;
        }
        let Some(entry_index) = self.entries.iter().position(|e| e.dir == project) else {
            return;
        };
        match result {
            Ok(inspect) => {
                self.verdicts
                    .insert(&self.entries[entry_index], Compat::from(&inspect.verdict));
                self.verdicts_dirty += 1;
                self.compat[entry_index] = self.current_compat(&self.entries[entry_index]);
                if self.selected == Some(entry_index)
                    && inspected_assignment(&self.views, &project).is_none()
                {
                    self.props = properties::from_schemas(&inspect.properties);
                }
                self.inspected.insert(project, *inspect);
                self.update_card(entry_index);
                // The edited monitor's wallpaper may have new capabilities.
                if self.selected == Some(entry_index) {
                    self.refresh_details();
                }
                self.load_monitor_settings(false);
            }
            Err(failure) => {
                if failure.code == Some(wlr_control::protocol::ErrorCode::PreflightFailed) {
                    let compat = Compat::Unsupported {
                        reason: compat::UnsupportedReason::Engine {
                            code: "preflight-failed".into(),
                            reason: failure.message.clone(),
                        },
                    };
                    self.verdicts.insert(&self.entries[entry_index], compat);
                    self.verdicts_dirty += 1;
                    self.compat[entry_index] = self.current_compat(&self.entries[entry_index]);
                    self.update_card(entry_index);
                }
            }
        }
        let pending = self.prefetching.len();
        self.backend(|b| b.set_verdicts_pending(i32::try_from(pending).unwrap_or(i32::MAX)));
        if self.verdicts_dirty >= 16 || (was_prefetch && pending == 0 && self.verdicts_dirty > 0) {
            self.save_verdicts();
        }
        if self.selected == Some(entry_index) {
            self.refresh_details();
        }
        if wizard_candidate || self.wizard.is_some() {
            self.update_picks();
        }
    }

    fn save_verdicts(&mut self) {
        if let Some(path) = self.verdicts_path.clone() {
            let result = self.verdicts.save(&path);
            self.report_save(UserFile::Verdicts, &path, result);
        }
        self.verdicts_dirty = 0;
    }

    fn start_prefetch(&mut self) {
        if !self.online || !self.prefs.prefetch_verdicts {
            return;
        }
        let candidates: Vec<usize> = self
            .rows
            .iter()
            .copied()
            .chain(0..self.entries.len())
            .filter(|&i| self.compat[i] == Compat::Unknown)
            .collect();
        let mut jobs: Vec<InspectJob> = Vec::new();
        for i in candidates {
            let job = self.inspect_job(&self.entries[i]);
            if self.prefetching.insert(job.project.clone()) {
                jobs.push(job);
            }
        }
        if jobs.is_empty() {
            return;
        }
        let pending = self.prefetching.len();
        self.backend(|b| b.set_verdicts_pending(i32::try_from(pending).unwrap_or(i32::MAX)));
        if let Some(link) = &self.link {
            link.inspect_later(jobs);
        }
    }

    /// Queues a command. Snapshot-based writes require a subscription generation.
    fn send(&mut self, request: Request, action: Pending) -> Option<Ticket> {
        if self.status.is_none() && matches!(action, Pending::FirstWallpaper { .. }) {
            return None;
        }
        let link = self.link.as_ref()?;
        let scope = CommandScope::for_request(&request, self.generation)?;
        let pending = PendingRequest::new(action, &request, &self.views, &mut self.feedback);
        if let (Pending::FirstWallpaper { .. }, Some((batch, _))) =
            (&pending.action, &pending.watch)
        {
            self.wizard_apply = Some(*batch);
        }
        let ticket = match scope {
            CommandScope::Independent => link.send(request),
            CommandScope::Subscription(generation) => link.send_in_generation(request, generation),
        };
        self.pending.insert(ticket, pending);
        self.refresh_applying();
        Some(ticket)
    }

    fn on_status(&mut self, status: Status, forget_source: Option<ForgetStatusSource>) -> bool {
        let first = self.status.is_none();
        if !self.receive_status(status) {
            return false;
        }
        if let (Some(status), Some(source)) = (&self.status, forget_source) {
            let requested_at = match source {
                ForgetStatusSource::Subscription => None,
                ForgetStatusSource::Read { requested_at } => Some(requested_at),
            };
            let gone = self.forget_confirm.observe_status(status, requested_at);
            self.outputs.retain(|info| !gone.contains(&info.name));
            if self.forget_confirm.next_deadline().is_none() {
                self.forget_status_timer.stop();
            }
        }
        self.reconcile_feedback();
        self.refresh_monitors();
        if first {
            self.inspect_selected();
        }
        self.refresh_details();
        self.open_demo();
        self.refresh_wizard();
        true
    }

    fn request_forget_status(&mut self) {
        if self.online
            && self.forget_confirm.next_deadline().is_some()
            && !self
                .pending_status
                .values()
                .any(|pending| matches!(pending, PendingStatus::Forget { .. }))
            && let Some((link, generation)) = self.link.as_ref().zip(self.generation)
        {
            self.forget_status_timer.stop();
            let requested_at = Instant::now();
            let ticket = link.refresh_status_in_generation(generation);
            self.pending_status
                .insert(ticket, PendingStatus::Forget { requested_at });
        }
    }

    fn schedule_forget_status(&self, min_delay: Duration) {
        self.forget_status_timer.stop();
        if self.online
            && let Some(deadline) = self.forget_confirm.next_deadline()
        {
            self.forget_status_timer.start(
                TimerMode::SingleShot,
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(min_delay),
                || with_app(App::request_forget_status),
            );
        }
    }

    fn receive_status(&mut self, status: Status) -> bool {
        let hotplug = model::connections_changed(self.status.as_ref(), &status);
        let web = self.status.as_ref().map(|s| s.installation.web.clone());
        if !update_status(&mut self.status, status) {
            return false;
        }
        if web.as_ref() != self.status.as_ref().map(|s| &s.installation.web) {
            self.refresh_compat();
            self.start_prefetch();
            self.update_picks();
        }
        self.sound_status();
        #[cfg(target_os = "linux")]
        crate::plasma_ui::status(self.status.as_ref());
        if hotplug && let Some(link) = &self.link {
            link.refresh_outputs();
        }
        if self.manager_edits.awaiting_status.is_some() {
            self.dispatch_manager_edit();
        }
        true
    }

    fn reconcile_feedback(&mut self) {
        if let Some(status) = &self.status {
            for notice in self.feedback.snapshot(status) {
                self.notice(notice);
            }
        }
        self.refresh_applying();
    }

    fn schedule_pending_check(&self, batch: apply_truth::Batch) {
        if let Some(deadline) = self.feedback.pending_deadline(batch) {
            Timer::single_shot(
                deadline.saturating_duration_since(Instant::now()),
                move || {
                    with_app(move |app| app.check_pending(batch));
                },
            );
        }
    }

    fn check_pending(&mut self, batch: apply_truth::Batch) {
        let Some(deadline) = self.feedback.pending_deadline(batch) else {
            return;
        };
        if Instant::now() < deadline {
            self.schedule_pending_check(batch);
        } else if let Some(link) = &self.link {
            self.pending_status
                .insert(link.refresh_status(), PendingStatus::Apply(batch));
        } else {
            self.on_pending_status(batch, None);
        }
    }

    /// Uses a deadline read to settle its watch. It can update an existing
    /// connection snapshot but cannot establish the connection's first status.
    fn on_pending_status(&mut self, batch: apply_truth::Batch, status: Option<Status>) {
        let mut deadline_status = status;
        let status = if self.status.is_some()
            && let Some(status) = deadline_status.take()
        {
            self.on_status(status, None);
            // The subscription may already have delivered a newer revision.
            self.status.as_ref()
        } else {
            deadline_status.as_ref()
        };
        for notice in self.feedback.expire(batch, Instant::now(), status) {
            self.notice_with_status(notice, deadline_status.as_ref());
        }
        self.refresh_applying();
        self.refresh_wizard();
        self.schedule_pending_check(batch);
    }

    /// Finishes the request and reconciles its watch before showing apply progress.
    fn on_done(&mut self, ticket: Ticket, result: Result<Reply, Failure>) {
        let window = &self.window;
        let link_generation = self.link.as_ref().zip(self.generation);
        let checked = self.checked();
        let mut read_forget_status = false;
        let done = DoneState {
            pending: &mut self.pending,
            manager_edit: self.manager_edits.in_flight,
            monitor_actions: &mut self.monitor_actions,
            forget_confirm: &mut self.forget_confirm,
            forget_deadline: Instant::now() + MANAGER_EDIT_PENDING_LIMIT,
        };
        let pending = done.take_pending(
            ticket,
            result.as_ref().map(|_| ()),
            || {
                link_generation
                    .is_none_or(|(link, generation)| link.is_current_generation(generation))
            },
            |confirm, actions, read| {
                read_forget_status = read;
                sync_monitor_actions(window, confirm, actions, &checked);
            },
        );
        if read_forget_status {
            self.request_forget_status();
        }
        let Some(pending) = pending else {
            return;
        };
        let mut failure_toast = result
            .as_ref()
            .err()
            .and_then(|failure| pending.failure_toast(failure, self.online));
        if let Some(CommandToast::Error { error, .. }) = &mut failure_toast
            && let Some((_, sent)) = &pending.watch
            && sent.assignments().any(|a| self.needs_browser_package(a))
        {
            *error = error.without_browser_package();
        }
        if pending.disconnected.is_some() {
            for notice in pending.finish_watch(&mut self.feedback, &result, Instant::now()) {
                self.notice(notice);
            }
            if let (Err(failure), Some(CommandToast::Error { code, error })) =
                (&result, failure_toast)
            {
                self.error_toast(code, error, &failure.message);
            }
            self.refresh_applying();
            return;
        }
        let action = &pending.action;
        // Show info that does not depend on the assignment watch as soon as the reply arrives.
        if let Some((code, arg)) = done_info_toast(failure_toast.as_ref(), false) {
            self.toast(1, code, arg, "");
            failure_toast = None;
        }
        let settings_changed = self.manager_edits.complete(ticket, &result, Instant::now());
        if matches!(action, Pending::Settings { .. }) {
            self.settings_busy = false;
            self.backend(|b| b.set_settings_busy(false));
        }
        if let Ok(
            Reply::Accepted { status, .. }
            | Reply::Status(status)
            | Reply::WallpaperAudio { status, .. },
        ) = &result
        {
            self.receive_status(status.clone());
            if matches!(action, Pending::Settings { .. }) {
                self.reset_knob_mixed_lines();
                self.backend(|b| {
                    b.set_settings_dirty(false);
                    if !b.get_mixed_presentation() {
                        b.set_mixed_presentation_values(SharedString::new());
                    }
                    if !b.get_mixed_pointer() {
                        b.set_mixed_pointer_values(SharedString::new());
                    }
                    if !b.get_mixed_occ() {
                        b.set_mixed_occ_values(SharedString::new());
                    }
                    if !b.get_mixed_fs() {
                        b.set_mixed_fs_values(SharedString::new());
                    }
                    if !b.get_mixed_fit() {
                        b.set_mixed_fit_values(SharedString::new());
                    }
                });
            }
            self.refresh_monitors();
            self.refresh_details();
        } else if settings_changed {
            self.refresh_manager_settings();
        }
        for notice in pending.finish_watch(&mut self.feedback, &result, Instant::now()) {
            self.notice(notice);
        }
        self.reconcile_feedback();
        let show_progress = pending.watch.as_ref().is_some_and(|(batch, _)| {
            self.feedback
                .should_show_progress(*batch, self.status.as_ref())
        });
        if let Some((code, arg)) = done_info_toast(failure_toast.as_ref(), show_progress) {
            self.toast(1, code, arg, "");
        }
        if let Some((batch, _)) = &pending.watch {
            self.schedule_pending_check(*batch);
        }
        self.refresh_wizard();
        if settings_changed {
            self.dispatch_manager_edit();
            self.schedule_manager_edit_check();
        }
        if let Pending::WallpaperAudio { key } = action {
            self.sound_done(key, &result);
        }
        match (result, action) {
            (Ok(_), pending) => match pending {
                Pending::Apply { .. }
                | Pending::Settings { .. }
                | Pending::Knob { .. }
                | Pending::FirstWallpaper { .. } => {}
                Pending::Remove { output } => self.toast(1, 3, output, ""),
                Pending::Forget { outputs } => {
                    self.outputs.retain(|info| !outputs.contains(&info.name));
                    self.refresh_monitors();
                    self.refresh_details();
                    self.toast(1, 29, &outputs.join(", "), "");
                }
                Pending::ManagerSwitch => self.toast(1, 30, "", ""),
                Pending::Stop => self.toast(1, 4, "", ""),
                Pending::Start => self.toast(1, 7, "", ""),
                Pending::Recover => self.toast(1, 9, "", ""),
                Pending::Pause { pause } => self.toast(1, if *pause { 5 } else { 6 }, "", ""),
                Pending::DesktopPolicy => self.toast(1, 8, "", ""),
                Pending::Preset => self.toast(1, 21, "", ""),
                Pending::GlobalSettings => self.toast(1, 22, "", ""),
                Pending::Property | Pending::WallpaperAudio { .. } => {}
                // `applied` without a new revision (nothing to drop) and
                // `reprepared` are both success: re-read what applies now.
                Pending::Reset { project } => {
                    if self
                        .selected
                        .and_then(|i| self.entries.get(i))
                        .is_some_and(|entry| &entry.dir == project)
                    {
                        self.assigned_details = None;
                        self.inspect_selected();
                        self.refresh_details();
                    }
                }
            },
            (Err(failure), _) => {
                let Some(CommandToast::Error { code, error }) = failure_toast else {
                    return;
                };
                match pending.form_failure(&failure, &mut self.form, self.status.as_ref()) {
                    FormFailure::Refilled => self.fill_fields(false),
                    FormFailure::ReloadKnob => self.load_monitor_settings(false),
                    FormFailure::Unchanged => {}
                }
                self.error_toast(code, error, &failure.message);
            }
        }
    }

    // ----- Actions ----------------------------------------------------------------

    /// What applying the selected wallpaper to the chosen monitors means.
    fn apply_choice(&self) -> Option<(ApplyChoice, String)> {
        let entry = self.selected.and_then(|i| self.entries.get(i))?;
        let outputs: Vec<String> = self
            .views
            .iter()
            .filter(|v| self.targets.contains(&v.name))
            .map(|v| v.name.clone())
            .collect();
        let label = format!("{} → {}", entry.meta.title, outputs.join(", "));
        let content = self
            .selected_inspection(&entry.dir)
            .map(assign::Content::of);
        let choice = ApplyChoice::of(entry, self.assets(), outputs, content);
        Some((choice, label))
    }

    /// Applies the selected wallpaper using the current connection's monitor status.
    pub fn apply(&mut self) {
        self.apply_with_content(None);
    }

    fn apply_with_content(&mut self, checked: Option<assign::Content>) {
        if !self.online || self.applying {
            return;
        }
        let Some(status) = self.status.as_ref() else {
            return;
        };
        let Some((mut choice, label)) = self.apply_choice() else {
            return;
        };
        if checked.is_some() {
            choice.content = checked;
        }
        match assign::apply_request(Some(status), &choice) {
            Ok(mut request) => {
                let takes = choice.content.map(|c| c.fit).unwrap_or_default();
                self.fit_memory.settle(Some(status), takes, &mut request);
                self.fit_rate(&mut request, &choice);
                self.apply_typed(&mut request, &choice.outputs);
                // Sound set before the wallpaper is on a monitor goes with it
                // (decision `gui/wallpaper-sound-in-details-panel`).
                if let Some((key, settings)) = self.sound_draft_for_apply(&choice.project)
                    && let Request::SetAssignment { wallpapers, .. } = &mut request
                {
                    wallpapers.insert(key, settings);
                }
                // One request for every monitor: one "applied" once all the
                // connected ones show it.
                self.send(request, Pending::Apply { label });
            }
            Err(error) => self.error_toast(15, errors::assign_key(&error), &error.to_string()),
        }
    }

    /// Puts a value typed but not yet accepted into `request`, for the monitors
    /// that already show the wallpaper. The others that show it get the value
    /// on its own, as after Enter.
    fn apply_typed(&mut self, request: &mut Request, chosen: &[String]) {
        let was_typing = self.typing.is_some();
        if let Some((name, wire)) = self.take_typed() {
            let (mut shown, mut others) = (BTreeSet::new(), Vec::new());
            for target in self.property_targets() {
                if chosen.iter().any(|output| output == target.output()) {
                    shown.insert(target.output().to_owned());
                } else {
                    others.push(target);
                }
            }
            assign::edit_assignments(request, |assignment| {
                if shown.contains(&assignment.output) {
                    assignment.properties.insert(name.clone(), wire.clone());
                }
            });
            if let Some(outputs) = output_set(&others) {
                self.send(
                    Request::SetProperty {
                        outputs,
                        values: BTreeMap::from([(name, wire)]),
                        mode: ApplyMode::Commit,
                    },
                    Pending::Property,
                );
            }
        }
        if was_typing {
            self.refresh_details();
            self.focus_grid();
        }
    }

    pub fn toggle_monitor(&mut self, name: &str) {
        if !self.targets.remove(name) {
            self.targets.insert(name.to_owned());
        }
        self.targets_touched = true;
        // Another set of checked monitors: the panel is filled again.
        self.backend(|b| b.set_settings_dirty(false));
        self.refresh_monitors();
        self.load_monitor_settings(true);
    }

    pub fn select_all_monitors(&mut self) {
        self.targets = self
            .views
            .iter()
            .filter(|v| v.is_connected())
            .map(|v| v.name.clone())
            .collect();
        self.targets_touched = true;
        self.refresh_monitors();
    }

    /// A property field got the focus. The rows stay as they are until it
    /// loses it, so that a new status does not wipe what is typed.
    fn typing_began(&mut self, name: &str) {
        self.typing = Some(Typing {
            name: name.to_owned(),
            text: None,
        });
    }

    fn typed(&mut self, name: &str, text: &str) {
        self.typing = Some(Typing {
            name: name.to_owned(),
            text: Some(text.to_owned()),
        });
    }

    fn typing_ended(&mut self, name: &str) {
        if self
            .typing
            .as_ref()
            .is_none_or(|typing| typing.name != name)
        {
            return;
        }
        self.typing = None;
        // The rows held back meanwhile. Not at once: another field may be
        // about to report that it has the focus now.
        Timer::single_shot(Duration::ZERO, || {
            with_app(|app| {
                if app.typing.is_none() {
                    app.refresh_details();
                }
            });
        });
    }

    /// The text `name` was typed as a value of its property.
    fn typed_value(&self, name: &str, text: &str) -> Option<PropertyValue> {
        let property = self.props.iter().find(|p| p.name == name)?;
        match property.kind {
            properties::PropertyKind::Slider { .. } => {
                property.slider_value(text.trim().parse().ok()?)
            }
            _ => Some(PropertyValue::Text(text.to_owned())),
        }
    }

    /// Enter in a property field.
    fn typed_accepted(&mut self, name: &str, text: &str) {
        let Some(value) = self.typed_value(name, text) else {
            return;
        };
        self.property_changed(name, value, ApplyMode::Commit);
        self.focus_grid();
    }

    /// Takes the text typed but not accepted as the value of its property.
    fn take_typed(&mut self) -> Option<(String, wlr_control::protocol::PropertyValue)> {
        let Typing { name, text } = self.typing.take()?;
        let value = self.typed_value(&name, &text?)?;
        let property = self.props.iter_mut().find(|p| p.name == name)?;
        if !properties::is_settable(&property.kind) || !property.set_value(&value) {
            return None;
        }
        let wire = property.typed_value()?;
        Some((name, wire))
    }

    /// The arrows and Ctrl+Enter go on from the grid.
    fn focus_grid(&self) {
        self.backend(|b| b.set_grid_focus_request(b.get_grid_focus_request().wrapping_add(1)));
    }

    fn slider_changed(&mut self, name: &str, input: f64, mode: ApplyMode) {
        let value = self
            .props
            .iter()
            .find(|p| p.name == name)
            .and_then(|p| p.slider_value(input));
        if let Some(value) = value {
            self.property_changed(name, value, mode);
        }
    }

    pub fn property_changed(&mut self, name: &str, value: PropertyValue, mode: ApplyMode) {
        let Some(property) = self.props.iter_mut().find(|p| p.name == name) else {
            return;
        };
        if !properties::is_settable(&property.kind) || !property.set_value(&value) {
            return;
        }
        let wire = property.typed_value();
        if mode == ApplyMode::Commit {
            self.typing = None;
        }
        let visible_before: Vec<bool> = {
            let values = properties::values_by_name(&self.props);
            self.props
                .iter()
                .map(|p| properties::is_visible(p, &values))
                .collect()
        };
        if mode == ApplyMode::Preview {
            let now = Instant::now();
            if self
                .last_preview
                .is_some_and(|last| now - last < PREVIEW_INTERVAL)
            {
                return;
            }
            self.last_preview = Some(now);
        }
        let Some(wire) = wire else {
            return;
        };
        let targets = self.property_targets();
        if !self.online {
            return;
        }
        if let Some(outputs) = output_set(&targets) {
            let request = Request::SetProperty {
                outputs,
                values: BTreeMap::from([(name.to_owned(), wire)]),
                mode,
            };
            self.send(request, Pending::Property);
        }
        // Conditions may show or hide other properties.
        let values = properties::values_by_name(&self.props);
        let visible_after: Vec<bool> = self
            .props
            .iter()
            .map(|p| properties::is_visible(p, &values))
            .collect();
        if visible_before != visible_after || mode == ApplyMode::Commit {
            self.refresh_details();
        }
    }

    /// Drop all user overrides with one manager request for all outputs showing the wallpaper.
    /// The panel re-reads the first output's effective preset or project values on success
    /// (decision `gui/property-reset-one`).
    pub fn reset_properties(&mut self) {
        self.reset(&Reset::All);
    }

    /// Drop one user override with one manager request for all outputs showing the wallpaper.
    pub fn reset_property(&mut self, name: &str) {
        self.reset(&Reset::One(name.to_owned()));
    }

    fn reset(&mut self, reset: &Reset) {
        if !self.online {
            return;
        }
        let Some(entry) = self.selected.and_then(|i| self.entries.get(i)) else {
            return;
        };
        let outputs: Vec<String> = self
            .property_targets()
            .iter()
            .map(|t| t.output().to_owned())
            .collect();
        let Some(request) = prop_reset::reset_request(&outputs, reset) else {
            return;
        };
        let project = entry.dir.clone();
        self.typing = None;
        self.send(request, Pending::Reset { project });
    }

    pub fn preset_chosen(&mut self, index: i32) {
        let Some(entry_index) = self.selected else {
            return;
        };
        let presets = self.presets_for(entry_index);
        let preset = usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| presets.get(i))
            .map(|&i| self.entries[i].dir.clone());
        let targets = self.preset_targets(entry_index);
        self.typing = None;
        if let Some(outputs) = output_set(&targets) {
            self.send(
                Request::SelectPreset {
                    outputs,
                    preset,
                    mode: ApplyMode::Commit,
                },
                Pending::Preset,
            );
        }
    }

    fn refresh_manager_settings(&self) {
        let settings = self
            .status
            .as_ref()
            .map(|s| self.manager_edits.effective_settings(&s.settings));
        self.backend(|b| {
            b.set_shared_processes(
                settings
                    .as_ref()
                    .is_none_or(ManagerSettings::shared_processes_or_default),
            );
            b.set_pointer_enabled(
                settings
                    .as_ref()
                    .is_none_or(ManagerSettings::pointer_or_default),
            );
            b.set_global_power_known(settings.is_some());
            let keep = settings
                .as_ref()
                .map_or(RecentWallpapers::DEFAULT_KEEP, recent_keep);
            let choices = wlr_gui::limits::recent_choices(keep);
            let chosen = settings
                .as_ref()
                .and_then(|_| choices.iter().position(|count| *count == keep));
            let labels: Vec<SharedString> = choices
                .iter()
                .map(|count| count.to_string().into())
                .collect();
            b.set_recent_choices(ModelRc::from(Rc::new(VecModel::from(labels))));
            b.set_recent_choice(chosen.map_or(-1, |index| i32::try_from(index).unwrap_or(-1)));
            if let Some(settings) = settings {
                show_global_fields(
                    b,
                    &view::global_fields_of(&settings.power.unwrap_or_default()),
                );
            }
        });
    }

    fn queue_manager_edit(&mut self, edit: ManagerEdit) {
        let Some(status) = self.status.as_ref().filter(|_| self.online) else {
            return;
        };
        self.manager_edits.enqueue(edit, &status.settings);
        self.refresh_manager_settings();
        self.dispatch_manager_edit();
    }

    fn dispatch_manager_edit(&mut self) {
        let was_waiting = self.manager_edits.awaiting_status.is_some();
        let next = self
            .manager_edits
            .next_request(self.status.as_ref(), Instant::now());
        if was_waiting && self.manager_edits.awaiting_status.is_none() {
            self.refresh_manager_settings();
        }
        if let Some((request, pending)) = next {
            self.manager_edits.in_flight = self.send(request, pending);
        }
        if let Some(edit) = self.manager_edits.start_status_read() {
            if let Some(link) = &self.link {
                self.pending_status
                    .insert(link.refresh_status(), PendingStatus::ManagerEdit(edit));
            } else {
                self.on_manager_edit_status(edit, None);
            }
        }
    }

    fn on_manager_edit_status(&mut self, edit: Ticket, status: Option<Status>) {
        if let Some(status) = status {
            self.on_status(status, None);
        }
        if let Some(loss) = self.manager_edits.finish_status_read(edit) {
            self.refresh_manager_settings();
            self.manager_edit_loss(loss);
        }
    }

    fn manager_edit_loss(&mut self, loss: ManagerEditLoss) {
        let code = match loss {
            ManagerEditLoss::Unsent => 42,
            ManagerEditLoss::Unknown => 43,
            ManagerEditLoss::UnknownWithUnsent => 44,
        };
        self.toast(2, code, "", "");
    }

    fn schedule_manager_edit_check(&self) {
        let Some(wait) = &self.manager_edits.awaiting_status else {
            return;
        };
        let ManagerEditWaitPhase::Waiting(deadline) = wait.phase else {
            return;
        };
        let ticket = wait.ticket;
        Timer::single_shot(
            deadline.saturating_duration_since(Instant::now()),
            move || {
                with_app(move |app| {
                    if app
                        .manager_edits
                        .awaiting_status
                        .as_ref()
                        .is_some_and(|wait| wait.ticket == ticket)
                    {
                        app.dispatch_manager_edit();
                        app.schedule_manager_edit_check();
                    }
                });
            },
        );
    }

    /// Sends the machine-wide power policies edited on the settings page.
    pub fn global_power_changed(&mut self) {
        let Some(fields) = self.backend(|b| view::GlobalFields {
            idle: (b.get_idle_mode(), b.get_idle_fps()),
            idle_after: b.get_idle_after(),
            locked: (b.get_locked_mode(), b.get_locked_fps()),
            battery: (b.get_battery_mode(), b.get_battery_fps()),
        }) else {
            return;
        };
        self.queue_manager_edit(ManagerEdit::Power(view::global_power_from(&fields)));
    }

    /// A click on a monitor: only it is checked, the panel sets it up.
    pub fn choose_only(&mut self, name: &str) {
        self.targets = BTreeSet::from([name.to_owned()]);
        self.targets_touched = true;
        self.backend(|b| b.set_settings_dirty(false));
        self.refresh_monitors();
        self.load_monitor_settings(true);
    }

    pub fn settings_edited(&mut self) {
        self.refresh_expected();
        let edited = self.edited_settings();
        let still_mixed = self.still_mixed();
        let dirty = edited
            .as_ref()
            .is_some_and(|edited| self.form.changed(edited, &still_mixed));
        self.backend(|b| b.set_settings_dirty(dirty));
    }

    /// Fields whose control still shows «different».
    fn still_mixed(&self) -> BTreeSet<wlr_gui::multi_edit::Field> {
        use wlr_gui::multi_edit::Field;
        self.backend(|b| {
            [
                (Field::FrameRate, b.get_mixed_frame()),
                (Field::Presentation, b.get_mixed_presentation()),
                (Field::Pointer, b.get_mixed_pointer()),
                (Field::VideoColor, b.get_mixed_video()),
                (Field::Occluded, b.get_mixed_occ()),
                (Field::Fullscreen, b.get_mixed_fs()),
                (Field::Fit, b.get_mixed_fit()),
            ]
            .into_iter()
            .filter_map(|(field, mixed)| mixed.then_some(field))
            .collect()
        })
        .unwrap_or_default()
    }

    pub fn settings_apply(&mut self) {
        if !self.online || self.settings_busy || self.form.reconfiguring(&self.views) {
            return;
        }
        let Some(settings) = self.edited_settings() else {
            return;
        };
        let edits = self.settings_edits(&settings);
        let output = edits
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        match knobs::settings_command(self.status.as_ref(), &edits, self.form.bases()) {
            Ok(request) => {
                // The user chose the placement here: nothing to bring back.
                for (name, edited) in &edits {
                    let before = self.form.own().iter().find(|(n, _)| n == name);
                    if before.is_some_and(|(_, own)| own.fit != edited.fit) {
                        self.fit_memory.forget(name);
                    }
                }
                self.settings_busy = true;
                self.backend(|b| b.set_settings_busy(true));
                self.send(request, Pending::Settings { output });
            }
            Err(error) => self.error_toast(15, errors::assign_key(&error), &error.to_string()),
        }
    }

    pub fn settings_reset(&mut self) {
        self.load_monitor_settings(true);
    }

    /// `action` on every checked monitor: one command (`outputs: [..]`).
    pub fn checked_command(&mut self, action: wlr_gui::multi_edit::Action, pending: Pending) {
        if let Some(request) = wlr_gui::multi_edit::command(action, &self.checked()) {
            self.monitor_command(request, pending);
        }
    }

    /// «Start» beside the state line: the wallpapers the manager stopped after a
    /// failure, not those the person stopped.
    pub fn start_failed(&mut self) {
        let failed = self
            .status
            .as_ref()
            .map(|status| wlr_gui::model::Activity::of(&status.outputs).failed_stopped)
            .unwrap_or_default();
        if let Some(request) = wlr_gui::multi_edit::command(Action::Start, &failed) {
            self.monitor_command(request, Pending::Start);
        }
    }

    /// «Forget» of disconnected monitors: asks first (nothing is sent until
    /// the user confirms); one that is connected again is named instead.
    pub fn forget(&mut self, names: Vec<String>) {
        let outputs: Vec<(String, bool)> = names
            .into_iter()
            .map(|name| {
                let connected = self
                    .views
                    .iter()
                    .any(|v| v.name == name && v.is_connected());
                (name, connected)
            })
            .collect();
        if let Err(connected) = self.forget_confirm.ask(&outputs) {
            self.toast(2, 32, &connected.join(", "), "");
        }
        self.sync_monitor_actions();
    }

    /// «Forget» in the question: one `forget-output` of the asked monitors.
    pub fn forget_confirmed(&mut self) {
        let views = &self.views;
        if let Ok(Some(request)) = self.forget_confirm.confirm(|name| {
            views
                .iter()
                .any(|view| view.name == name && view.is_connected())
        }) {
            let outputs = self.forget_confirm.pending().unwrap_or_default().to_vec();
            let pending = Pending::Forget { outputs };
            let started = self.start_monitor_action(request, pending);
            self.forget_confirm.record_start(started);
        }
        self.sync_monitor_actions();
    }

    /// «Cancel» or Esc in the question: nothing is sent.
    pub fn forget_cancelled(&mut self) {
        self.forget_confirm.cancel();
        self.sync_monitor_actions();
    }

    /// «One process for identical wallpapers» switched on the settings page.
    pub fn shared_processes_changed(&mut self, on: bool) {
        self.queue_manager_edit(ManagerEdit::SharedProcesses(on));
    }

    /// «Wallpapers react to the mouse» switched on the settings page.
    pub fn pointer_enabled_changed(&mut self, on: bool) {
        self.queue_manager_edit(ManagerEdit::Pointer(on));
    }

    /// A number of «Recent wallpapers kept ready» chosen on the settings page.
    pub fn recent_chosen(&mut self, index: i32) {
        let Some(shown) = self
            .status
            .as_ref()
            .map(|status| self.manager_edits.effective_settings(&status.settings))
        else {
            return;
        };
        let choices = wlr_gui::limits::recent_choices(recent_keep(&shown));
        if let Some(keep) = usize::try_from(index).ok().and_then(|i| choices.get(i)) {
            self.queue_manager_edit(ManagerEdit::Recent(*keep));
        }
    }

    pub fn monitor_command(&mut self, request: Request, pending: Pending) {
        self.start_monitor_action(request, pending);
        self.sync_monitor_actions();
    }

    fn start_monitor_action(&mut self, request: Request, pending: Pending) -> Start<Ticket> {
        // Sending updates the controller's pending requests. Link events arrive on a later UI turn.
        let mut gate = std::mem::take(&mut self.monitor_actions);
        let started = queue_monitor_command(&mut gate, self.online, request, |request| {
            self.send(request, pending)
        });
        self.monitor_actions = gate;
        started
    }

    fn sync_monitor_actions(&self) {
        sync_monitor_actions(
            &self.window,
            &self.forget_confirm,
            &self.monitor_actions,
            &self.checked(),
        );
    }

    pub fn add_folder(&mut self) {
        let text = self
            .backend(|b| b.get_new_folder().to_string())
            .unwrap_or_default();
        let path = PathBuf::from(expand_home(text.trim()));
        if path.is_dir() && self.prefs.add_folder(path) {
            self.save_prefs();
            self.backend(|b| b.set_new_folder(SharedString::new()));
            self.toast(1, 17, "", "");
            self.start_scan();
        } else {
            self.toast(2, 18, "", &text);
        }
    }

    pub fn remove_folder(&mut self, path: &str) {
        let before = self.prefs.library_folders.len();
        self.prefs.library_folders.retain(|p| p != Path::new(path));
        if self.prefs.library_folders.len() != before {
            self.save_prefs();
            self.start_scan();
        }
    }

    /// Starts to watch the settings file.
    fn keep_settings(&mut self) {
        let Some(path) = &self.settings_path else {
            return;
        };
        match Keeper::start(path, |news| post(move |app| app.on_settings(news))) {
            Ok(keeper) => self.keeper = Some(keeper),
            Err(error) => {
                let reason = error.to_string();
                eprintln!("wallarium-picker: {}: {reason}", path.display());
                self.settings_trouble = Some(Trouble::Unreadable(reason));
            }
        }
        self.show_settings_trouble();
    }

    /// The window was closed while another program kept the file busy.
    fn say_lost_settings(&mut self) {
        if std::mem::take(&mut self.state.settings_lost) {
            self.save_state();
            let text = tr!(
                "The last change of the settings was not written: the file was busy. Make it again."
            );
            self.toast(2, 0, text, "");
        }
    }

    /// The person saved the file, or our own change is in it.
    fn on_settings(&mut self, news: News) {
        match news {
            News::Seen { seen, changes } if changes >= self.settings_calls => {
                self.settings_trouble = seen.trouble;
                self.show_settings_trouble();
                if let Some(settings) = &seen.settings {
                    let prefs = Prefs::of(settings, self.home.as_deref());
                    self.ledger.seen(prefs.clone());
                    self.take_prefs(prefs);
                }
            }
            News::Seen { .. } => {}
            News::Waiting(reason) => self.toast(
                2,
                0,
                tr!("The settings are not written yet. The window keeps trying."),
                &reason,
            ),
            News::Saved(result) => {
                if result.is_err() {
                    self.ledger.refused();
                }
                let path = self.settings_path.clone().unwrap_or_default();
                let result =
                    result.map_err(|error| std::io::Error::other(settings_keeper::refusal(&error)));
                self.report_save(UserFile::Settings, &path, result);
            }
        }
    }

    /// Makes the settings of the file act: only what differs is done anew.
    fn take_prefs(&mut self, prefs: Prefs) {
        let before = std::mem::replace(&mut self.prefs, prefs);
        let now = self.prefs.clone();
        if before == now {
            return;
        }
        if before.theme != now.theme || before.font_scale != now.font_scale {
            self.apply_appearance();
        }
        if before.language != now.language {
            self.backend(|b| b.set_language_choice(now.language.index()));
            apply_language(now.language.resolve());
            self.relocalize();
        }
        if before.assets_dir != now.assets_dir {
            self.assets_changed();
        }
        if before.library_folders != now.library_folders
            || before.disabled_sources != now.disabled_sources
        {
            self.refresh_sources();
            self.start_scan();
        }
        if before.prefetch_verdicts != now.prefetch_verdicts {
            self.backend(|b| b.set_prefetch_verdicts(now.prefetch_verdicts));
            self.prefetch_switched();
        }
    }

    fn show_settings_trouble(&self) {
        let (code, line, reason) = match &self.settings_trouble {
            None => (0, 0, ""),
            Some(Trouble::ReadOnly) => (1, 0, ""),
            Some(Trouble::Mistake(line)) => (2, i32::try_from(*line).unwrap_or(i32::MAX), ""),
            Some(Trouble::Unreadable(reason)) => (3, 0, reason.as_str()),
        };
        let path = self.settings_path.as_deref();
        let path = path.map(|path| wlr_gui::paths::shown(path, self.home.as_deref()));
        self.backend(|b| {
            b.set_settings_file(path.unwrap_or_default().into());
            b.set_settings_trouble(code);
            b.set_settings_mistake_line(line);
            b.set_settings_unreadable(reason.into());
        });
    }

    /// Writes what was changed here into the settings file.
    fn save_prefs(&mut self) {
        if let Some(keeper) = &self.keeper {
            let changes = self.ledger.send(&self.prefs, self.home.as_deref());
            self.settings_calls = keeper.change(changes);
        }
    }

    fn save_state(&self) {
        if let Some(path) = &self.state_path
            && let Err(error) = self.state.save(path)
        {
            eprintln!("wallarium-picker: {}: {error}", path.display());
        }
    }

    /// Logs a failed write of a user file and shows a quiet notice on the
    /// first failure since the last success (decision `gui/write-errors-reported`).
    fn report_save(&mut self, file: UserFile, path: &Path, result: std::io::Result<()>) {
        let Some(failure) = self.save_errors.record(file, path, result) else {
            return;
        };
        eprintln!("wallarium-picker: {failure}");
        if failure.notify {
            let code = match file {
                UserFile::Settings => TOAST_PREFS_NOT_SAVED,
                UserFile::Verdicts => TOAST_VERDICTS_NOT_SAVED,
            };
            self.toast(2, code, "", &failure.reason);
        }
    }

    pub fn filters_changed(&mut self) {
        let query = self.query();
        self.state.sort = query.sort.into();
        self.state.rating = query.rating.into();
        self.state.hide_unsupported = query.support == SupportFilter::HideUnsupported;
        self.save_state();
        self.refilter();
        self.queue_thumbnails();
    }

    /// The settings' language switch: saves the choice and changes the
    /// language live — Slint re-evaluates its `@tr` bindings, the strings
    /// built in Rust are built again.
    pub fn language_chosen(&mut self, index: i32) {
        let Some(choice) = LanguageChoice::from_index(index) else {
            return;
        };
        if choice == self.prefs.language {
            return;
        }
        self.prefs.language = choice;
        self.save_prefs();
        apply_language(choice.resolve());
        self.relocalize();
    }

    /// Rebuilds the models that carry text made in Rust or read from Slint
    /// labels: the tag list, the cards, the details and the monitor settings.
    /// Property labels of the wallpaper already shown follow on the next selection.
    fn relocalize(&mut self) {
        let all_tags = self.backend(|b| b.get_all_tags_label()).unwrap_or_default();
        let tag_labels: Vec<SharedString> = std::iter::once(all_tags)
            .chain(self.tags.iter().map(|t| SharedString::from(t.as_str())))
            .collect();
        self.backend(|b| b.set_tags(view::strings(tag_labels)));
        self.refilter();
        self.refresh_details();
        self.load_monitor_settings(false);
    }

    pub fn prefetch_changed(&mut self) {
        self.prefs.prefetch_verdicts = self.backend(|b| b.get_prefetch_verdicts()).unwrap_or(true);
        self.save_prefs();
        self.prefetch_switched();
    }

    fn prefetch_switched(&mut self) {
        if self.prefs.prefetch_verdicts {
            self.start_prefetch();
        } else {
            if let Some(link) = &self.link {
                link.clear_background();
            }
            self.prefetching.clear();
            self.backend(|b| b.set_verdicts_pending(0));
        }
    }

    /// Plays the animated preview of the selection while the catalog shows
    /// it; on other pages nothing decodes frames nobody sees.
    fn sync_selected_player(&self) {
        let on_catalog = self.backend(|b| b.get_page() == 0).unwrap_or(true);
        let preview = self
            .selected
            .and_then(|i| self.entries.get(i))
            .filter(|entry| entry.animated_preview())
            .and_then(|entry| entry.meta.preview.clone());
        if let Some(player) = &self.selected_player {
            match preview.filter(|_| on_catalog) {
                Some(path) => {
                    player.play(path);
                }
                None => {
                    player.stop();
                }
            }
        }
        self.backend(|b| b.set_selected_frame_ready(false));
    }

    pub fn page_changed(&mut self, page: i32) {
        // The catalog hides: its previews stop (hover leave is not reported
        // for an invisible card); they start again when it comes back.
        if page != 0 {
            self.hover = None;
            self.hover_timer.stop();
            if let Some(player) = &self.hover_player {
                player.stop();
            }
            self.backend(|b| {
                b.set_hover_row(-1);
                b.set_hover_frame_ready(false);
            });
        }
        self.sync_selected_player();
        if page == 1 {
            self.refresh_monitors();
            if let Some(link) = &self.link {
                link.refresh_outputs();
            }
        }
    }

    /// Show the requested page, raise the window and apply the forwarded launch options.
    pub fn launch(&mut self, launch: Launch) {
        self.show_page(launch.page);
        if let Some(window) = self.window() {
            wlr_gui::activation::raise(
                &raise::WinitRaise(window.window()),
                launch.activation_token.as_deref(),
                |step| eprintln!("wallarium-picker: raise: {step}"),
            );
        }
        if launch.all_monitors {
            self.all_monitors = true;
            self.targets_touched = false;
        }
        if launch.apply {
            if launch.select.is_some() {
                self.pending_select = None;
            }
            let selected = self.selected.and_then(|i| self.entries.get(i));
            self.pending_apply = Some(LaunchApply::capture(
                launch.select,
                selected,
                launch.all_monitors,
            ));
        } else if launch.select.is_some() {
            self.pending_select = launch.select;
            // Before the first scan ends, `on_scanned` selects it.
            if !self.entries.is_empty() {
                self.select_pending();
            }
        }
        self.refresh_monitors();
        self.try_launch_apply();
    }

    fn try_launch_apply(&mut self) {
        let Some(apply) = &mut self.pending_apply else {
            return;
        };
        if matches!(apply.target, LaunchTarget::Resolve) && !self.catalog_scanned {
            return;
        }
        let resolved = apply.resolve(&self.entries, &self.rows);
        let Some(entry) = apply.entry(&self.entries) else {
            self.launch_apply_error(false);
            return;
        };
        if resolved.is_some() {
            self.select_launch_entry(entry);
        }
        if !compat::static_verdict(&self.entries[entry]).is_usable() {
            self.launch_apply_error(true);
            return;
        }
        if !self.online || self.status.is_none() || self.applying {
            return;
        }
        let Some(apply) = &self.pending_apply else {
            return;
        };
        match apply.inspection {
            LaunchInspection::Needed => {
                if let Some(link) = &self.link {
                    let ticket = link.inspect_for_apply(self.inspect_job(&self.entries[entry]));
                    if let Some(apply) = &mut self.pending_apply {
                        apply.inspection = LaunchInspection::Pending(ticket);
                    }
                }
            }
            LaunchInspection::Pending(_) => {}
            LaunchInspection::Ready(content) => {
                let all_monitors = apply.all_monitors;
                self.pending_apply = None;
                self.select_launch_entry(entry);
                if all_monitors {
                    self.select_all_monitors();
                }
                self.apply_with_content(Some(content));
            }
        }
    }

    fn select_launch_entry(&mut self, entry: usize) {
        let row = self.rows.iter().position(|&i| i == entry);
        self.select_entry(entry, row);
        if row.is_some() {
            self.reveal_selection();
        }
    }

    fn on_launch_inspected(
        &mut self,
        ticket: Option<Ticket>,
        result: &Result<Box<Inspect>, Failure>,
    ) {
        if self
            .pending_apply
            .as_mut()
            .is_some_and(|apply| apply.inspection_failed(ticket, result))
        {
            self.launch_apply_error(true);
        }
    }

    fn launch_apply_error(&mut self, unavailable: bool) {
        let Some(apply) = self.pending_apply.take() else {
            return;
        };
        let code = match (apply.selector.is_some(), unavailable) {
            (true, false) => 45,
            (true, true) => 46,
            (false, _) => 47,
        };
        self.toast(2, code, apply.selector.as_deref().unwrap_or_default(), "");
    }

    pub fn show_page(&mut self, page: Page) {
        let code = page_code(page);
        self.backend(|b| b.set_page(code));
        self.page_changed(code);
        if let Some(window) = self.window() {
            let _ = window.show();
        }
    }

    pub fn reconnect(&self) {
        if let Some(link) = &self.link {
            link.reconnect_now();
        }
    }

    pub fn rescan(&mut self) {
        self.start_scan();
    }

    pub fn open_folder(&self, dir: &str) {
        crate::open_in_file_manager(Path::new(dir));
    }

    // ----- Toasts -------------------------------------------------------------------

    /// An error toast: headline `code`, the human text of `error` and the
    /// manager's raw `detail` under "Details".
    pub fn error_toast(&mut self, code: i32, error: ErrorKey, detail: &str) {
        self.push_toast(2, code, error, "", detail);
    }

    /// Shows what [`Feedback`] concluded, using the current monitor status.
    fn notice(&mut self, notice: Notice) {
        self.notice_with_status(notice, None);
    }

    /// A deadline snapshot can supply failure details before the connection has status.
    fn notice_with_status(&mut self, notice: Notice, snapshot: Option<&Status>) {
        self.wizard_notice(&notice);
        let status = snapshot.or(self.status.as_ref());
        match notice {
            Notice::Unknown { label } => self.toast(1, 36, &label, ""),
            Notice::Deferred { label } => self.toast(1, 31, &label, ""),
            Notice::Applied {
                kind: Kind::Wallpaper | Kind::FirstWallpaper,
                label,
            } => self.toast(1, 1, &label, ""),
            Notice::Applied {
                kind: Kind::Settings,
                label,
            } => self.toast(1, 28, &label, ""),
            Notice::NotStarted {
                output,
                message,
                code,
            } => {
                let error = if code == Some(wlr_control::protocol::RejectedCode::RecoveryRequired) {
                    ErrorKey::RecoveryRequired
                } else {
                    status
                        .and_then(|status| status.outputs.iter().find(|item| item.name == output))
                        .and_then(|item| item.last_failure.as_ref())
                        .map_or(ErrorKey::DisplayFailed, |failure| {
                            problem::key(&failure.code)
                        })
                };
                self.push_toast(2, 27, error, &output, &message);
            }
            Notice::NotApplied {
                output,
                project,
                preset,
                message,
                code,
            } => {
                let rejection = apply_truth::rejection(
                    status,
                    &output,
                    project.as_deref(),
                    preset.as_deref(),
                    &message,
                    code,
                );
                let title = (!rejection.project.as_os_str().is_empty()).then(|| {
                    self.entries
                        .iter()
                        .find(|e| e.dir == rejection.catalog_dir())
                        .or_else(|| self.entries.iter().find(|e| e.dir == rejection.project))
                        .map_or_else(|| rejection.folder_name(), |e| e.meta.title.clone())
                });
                let mut data = view::rejected(Some((&rejection, title.as_deref())));
                if title.is_none() {
                    data.title = SharedString::new();
                }
                let detail = data.detail.to_string();
                self.push(2, 0, ErrorKey::None, "", &detail, data);
            }
        }
    }

    pub fn toast(&mut self, kind: i32, code: i32, arg: &str, detail: &str) {
        self.push_toast(kind, code, ErrorKey::None, arg, detail);
    }

    fn push_toast(&mut self, kind: i32, code: i32, error: ErrorKey, arg: &str, detail: &str) {
        self.push(kind, code, error, arg, detail, RejectedData::default());
    }

    fn push(
        &mut self,
        kind: i32,
        code: i32,
        error: ErrorKey,
        arg: &str,
        detail: &str,
        rejected: RejectedData,
    ) {
        self.toast_stack.push(toasts::Notification {
            kind,
            code,
            error,
            arg: arg.to_owned(),
            detail: detail.to_owned(),
            rejected,
        });
        self.sync_toast_rows();
    }

    /// Pin a toast while "Details" is open and restart its lifetime on close.
    pub fn expand_toast(&mut self, id: i32) {
        let Some((index, row)) = self
            .toast_stack
            .rows()
            .iter()
            .enumerate()
            .find(|(_, row)| row.id() == id && !row.is_placeholder() && !row.is_collapsing())
        else {
            return;
        };
        let Some(mut toast) = self.toasts.row_data(index).filter(|toast| toast.id == id) else {
            return;
        };

        let is_error = row.notification().is_error();
        let expanded = !toast.expanded;
        toast.expanded = expanded;
        self.toasts.set_row_data(index, toast);
        if expanded {
            let _ = self.toast_stack.keep_open(id);
            self.toast_timers.retain(|(timer_id, _)| *timer_id != id);
        } else {
            self.toast_stack.release(id);
            self.toast_timers
                .push((id, Self::toast_lifetime_timer(id, is_error)));
            self.sync_toast_rows();
        }
    }

    pub fn dismiss_toast(&mut self, id: i32) {
        self.toast_stack.dismiss(id);
        self.sync_toast_rows();
    }

    fn expire_toast(&mut self, id: i32) {
        self.toast_timers.retain(|(timer_id, _)| *timer_id != id);
        self.toast_stack.expire(id);
        self.sync_toast_rows();
    }

    fn toasts_hovered(&mut self, hovered: bool) {
        if hovered {
            self.toast_stack.pointer_entered();
        } else {
            self.toast_stack.pointer_left();
            self.sync_toast_rows();
        }
    }

    fn toast_collapsed(&mut self, id: i32) {
        if let Some(row) = self.toast_stack.finish_collapse(id) {
            self.toasts.remove(row);
            self.sync_toast_rows();
        }
    }

    fn toast_lifetime_timer(id: i32, is_error: bool) -> Timer {
        let timer = Timer::default();
        let life = if is_error {
            Duration::from_secs(9)
        } else {
            Duration::from_millis(4500)
        };
        timer.start(TimerMode::SingleShot, life, move || {
            with_app(move |app| app.expire_toast(id));
        });
        timer
    }

    fn sync_toast_rows(&mut self) {
        // Stack only prepends new rows. toast_collapsed removes completed rows
        // from the model by their former index, so survivors keep their delegates.
        for (index, row) in self.toast_stack.rows().iter().enumerate() {
            let id = row.id();
            let placeholder = row.is_placeholder();
            let collapsing = row.is_collapsing();
            if let Some(mut toast) = self.toasts.row_data(index).filter(|toast| toast.id == id) {
                if toast.placeholder != placeholder || toast.collapsing != collapsing {
                    self.toast_timers.retain(|(timer_id, _)| *timer_id != id);
                    toast.placeholder = placeholder;
                    toast.collapsing = collapsing;
                    self.toasts.set_row_data(index, toast);
                }
                continue;
            }

            let notification = row.notification();
            self.toasts.insert(
                index,
                ToastData {
                    id,
                    kind: notification.kind,
                    code: notification.code,
                    error: notification.error.index(),
                    expanded: false,
                    placeholder,
                    collapsing,
                    arg: notification.arg.as_str().into(),
                    detail: notification
                        .detail
                        .chars()
                        .take(600)
                        .collect::<String>()
                        .into(),
                    rejected: notification.rejected.clone(),
                },
            );
            // The lifetime starts when the toast reaches the UI.
            self.toast_timers
                .push((id, Self::toast_lifetime_timer(id, notification.is_error())));
        }
        debug_assert_eq!(self.toasts.row_count(), self.toast_stack.rows().len());
    }

    /// Saves caches before the window closes.
    pub fn shutdown(&mut self) {
        drop(self.frame_stats.take());
        // Writes the last change, or remembers to say that it is lost.
        if let Some(Err(error)) = self.keeper.take().map(Keeper::close) {
            eprintln!("wallarium-picker: the last change is lost: {error}");
            self.state.settings_lost = true;
            self.save_state();
        }
        if self.verdicts_dirty > 0 {
            self.save_verdicts();
        }
        self.link = None;
        self.thumbs = None;
    }
}

#[derive(Debug, Clone, Copy)]
enum Slot {
    Hover,
    Selected,
}

/// Makes `language` current for the strings built in Rust and for the
/// translations bundled into the window.
fn apply_language(language: i18n::Language) {
    i18n::set_language(language);
    if let Err(error) = slint::select_bundled_translation(language.code()) {
        eprintln!(
            "wallarium-picker: language {} not selected: {error:?}",
            language.code()
        );
    }
}

/// Whether the checked monitors chose different modes for a power policy.
fn policy_modes_differ(
    own: &[(String, Settings)],
    policy: impl Fn(&Settings) -> &wlr_control::protocol::PowerPolicy,
) -> bool {
    own.windows(2)
        .any(|pair| policy(&pair[0].1).mode != policy(&pair[1].1).mode)
}

/// The outputs of `targets` as one set; `None` for none.
fn update_status(current: &mut Option<Status>, incoming: Status) -> bool {
    if current
        .as_ref()
        .is_some_and(|status| status.revision > incoming.revision)
    {
        return false;
    }
    *current = Some(incoming);
    true
}

fn current_link_event(current: Option<Generation>, event: &LinkEvent) -> bool {
    match event {
        LinkEvent::StatusRead { generation, .. }
        | LinkEvent::Outputs { generation, .. }
        | LinkEvent::Inspected { generation, .. } => current == Some(*generation),
        _ => true,
    }
}

fn queue_monitor_command(
    gate: &mut Gate<Ticket>,
    online: bool,
    request: Request,
    send: impl FnOnce(Request) -> Option<Ticket>,
) -> Start<Ticket> {
    if online {
        gate.start(request, send)
    } else {
        Start::NotSent
    }
}

fn sync_monitor_actions(
    window: &slint::Weak<AppWindow>,
    forget_confirm: &ForgetConfirm,
    monitor_actions: &Gate<Ticket>,
    checked: &[String],
) {
    if let Some(window) = window.upgrade() {
        let b = window.global::<Backend>();
        let dialog = forget_confirm.pending();
        let checked_busy = monitor_actions.busy(Some(checked));
        b.set_forget_busy(forget_confirm.is_sending());
        b.set_forget_blocked(
            forget_confirm.result_unknown()
                || dialog.is_some_and(|outputs| monitor_actions.busy(Some(outputs))),
        );
        b.set_remove_busy(checked_busy);
        b.set_run_checked_busy(checked_busy);
        b.set_run_all_busy(monitor_actions.busy(None));
        b.set_forget_error(forget_confirm.error().unwrap_or(ErrorKey::None).index());
        b.set_forget_detail(forget_confirm.detail().unwrap_or_default().into());
        if let Some(question) = forget_confirm.question() {
            b.set_forget_question(question.into());
        }
        b.set_forget_asking(dialog.is_some());
    }
}

fn settings_with_edits<'a>(
    current: &ManagerSettings,
    edits: impl IntoIterator<Item = &'a ManagerEdit>,
) -> ManagerSettings {
    let mut settings = current.clone();
    for edit in edits {
        edit.apply(&mut settings);
    }
    settings
}

fn inspected_assignment<'a>(views: &'a [OutputView], project: &Path) -> Option<&'a Assignment> {
    views
        .iter()
        .filter_map(OutputView::desired)
        .find(|assignment| is_assigned_project(assignment, project))
}

fn is_assigned_project(assignment: &Assignment, project: &Path) -> bool {
    assignment.project == project || assignment.preset.as_deref() == Some(project)
}

fn assigned_inspect_job(project: &Path, assignment: &Assignment) -> InspectJob {
    InspectJob::for_output(project.to_path_buf(), assignment.output.clone())
}

fn output_set(targets: &[Target]) -> Option<OutputSet> {
    OutputSet::new(targets.iter().map(|t| t.output().to_owned()).collect()).ok()
}

fn page_code(page: Page) -> i32 {
    match page {
        Page::Catalog => 0,
        Page::Monitors => 1,
        Page::Settings => 2,
    }
}

fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), wlr_gui::paths::home()) {
        (Some(rest), Some(home)) => home.join(rest).display().to_string(),
        _ => path.to_owned(),
    }
}

fn wire_callbacks(window: &AppWindow) {
    let b = window.global::<Backend>();
    b.on_query_changed(|| with_app(App::query_edited));
    b.on_query_flush(|| with_app(App::query_flush));
    b.on_grid_columns_changed(|| with_app(App::resize_card_grid));
    b.on_grid_step(|code, current, len, cols, visible, row| {
        let step = wlr_gui::grid::Nav::from_code(code).and_then(|nav| {
            wlr_gui::grid::step(
                usize::try_from(current).ok(),
                usize::try_from(len).unwrap_or(0),
                usize::try_from(cols).unwrap_or(1),
                wlr_gui::grid::page_rows(visible, row),
                nav,
            )
        });
        step.and_then(|row| i32::try_from(row).ok()).unwrap_or(-1)
    });
    b.on_filters_changed(|| with_app(App::filters_changed));
    b.on_select_row(|row| with_app(move |app| app.select_row(usize::try_from(row).unwrap_or(0))));
    b.on_hover_row_changed(|row, inside| with_app(move |app| app.hover_changed(row, inside)));
    b.on_toggle_monitor(|name| with_app(move |app| app.toggle_monitor(&name)));
    b.on_select_all_monitors(|| with_app(App::select_all_monitors));
    b.on_apply(|| with_app(App::apply));
    b.on_open_folder(|dir| with_app(move |app| app.open_folder(&dir)));

    b.on_prop_slider(|name, value, final_| {
        let mode = if final_ {
            ApplyMode::Commit
        } else {
            ApplyMode::Preview
        };
        with_app(move |app| app.slider_changed(&name, f64::from(value), mode));
    });
    b.on_prop_number(|name, text| with_app(move |app| app.typed_accepted(&name, &text)));
    b.on_prop_edit_begin(|name| with_app(move |app| app.typing_began(&name)));
    b.on_prop_edited(|name, text| with_app(move |app| app.typed(&name, &text)));
    b.on_prop_edit_end(|name| with_app(move |app| app.typing_ended(&name)));
    b.on_prop_bool(|name, value| {
        with_app(move |app| {
            app.property_changed(&name, PropertyValue::Bool(value), ApplyMode::Commit);
        })
    });
    b.on_prop_color(|name, color, final_| {
        let to_unit = |v: u8| f32::from(v) / 255.0;
        let rgb = PropertyValue::Color([
            to_unit(color.red()),
            to_unit(color.green()),
            to_unit(color.blue()),
        ]);
        let mode = if final_ {
            ApplyMode::Commit
        } else {
            ApplyMode::Preview
        };
        with_app(move |app| app.property_changed(&name, rgb, mode));
    });
    b.on_prop_combo(|name, index| {
        with_app(move |app| {
            let value = app
                .props
                .iter()
                .find(|p| p.name == name.as_str())
                .and_then(|p| match &p.kind {
                    PropertyKind::Combo { options, .. } => usize::try_from(index)
                        .ok()
                        .and_then(|i| options.get(i))
                        .map(|o| PropertyValue::Combo(o.value.clone())),
                    _ => None,
                });
            if let Some(value) = value {
                app.property_changed(&name, value, ApplyMode::Commit);
            }
        });
    });
    b.on_prop_text(|name, text| with_app(move |app| app.typed_accepted(&name, &text)));
    b.on_prop_reset(|| with_app(App::reset_properties));
    b.on_prop_reset_one(|name| with_app(move |app| app.reset_property(&name)));
    b.on_preset_chosen(|index| with_app(move |app| app.preset_chosen(index)));
    b.on_sound_volume_changed(|value, done| {
        with_app(move |app| app.sound_volume_changed(value, done));
    });
    b.on_sound_mute_changed(|mute| with_app(move |app| app.sound_mute_changed(mute)));
    b.on_sound_analysis_changed(|on| with_app(move |app| app.sound_analysis_changed(on)));
    b.on_global_power_changed(|| with_app(App::global_power_changed));

    b.on_choose_only(|name| with_app(move |app| app.choose_only(&name)));
    b.on_settings_edited(|| with_app(App::settings_edited));
    b.on_settings_apply(|| with_app(App::settings_apply));
    b.on_settings_reset(|| with_app(App::settings_reset));
    b.on_pause_checked(|pause| {
        let action = if pause { Action::Pause } else { Action::Resume };
        with_app(move |app| app.checked_command(action, Pending::Pause { pause }));
    });
    b.on_stop_checked(|| with_app(|app| app.checked_command(Action::Stop, Pending::Stop)));
    b.on_start_checked(|| with_app(|app| app.checked_command(Action::Start, Pending::Start)));
    b.on_recover_checked(|| {
        with_app(|app| app.checked_command(Action::Recover, Pending::Recover));
    });
    b.on_remove_checked(|| {
        with_app(|app| {
            let output = app.checked().join(", ");
            app.checked_command(Action::Remove, Pending::Remove { output });
        });
    });
    b.on_forget_checked(|| with_app(|app| app.forget(app.checked())));
    b.on_forget_monitor(|name| {
        let output = name.to_string();
        with_app(move |app| app.forget(vec![output]));
    });
    b.on_forget_confirmed(|| with_app(App::forget_confirmed));
    b.on_forget_cancelled(|| with_app(App::forget_cancelled));
    b.on_shared_processes_changed(|on| with_app(move |app| app.shared_processes_changed(on)));
    b.on_pointer_enabled_changed(|on| with_app(move |app| app.pointer_enabled_changed(on)));
    b.on_recent_chosen(|index| with_app(move |app| app.recent_chosen(index)));
    b.on_fps_multiple_toggled(|on| with_app(move |app| app.knobs_multiple(on)));
    b.on_pause_all(|pause| {
        let request = if pause {
            Request::Pause { outputs: None }
        } else {
            Request::Resume { outputs: None }
        };
        with_app(move |app| app.monitor_command(request, Pending::Pause { pause }));
    });
    b.on_stop_all(|| {
        with_app(move |app| app.monitor_command(Request::Stop { outputs: None }, Pending::Stop))
    });
    b.on_recover_all(|| {
        with_app(move |app| {
            app.monitor_command(Request::Recover { outputs: None }, Pending::Recover);
        })
    });
    b.on_start_failed(|| with_app(App::start_failed));
    b.on_start_all(|| {
        with_app(move |app| app.monitor_command(Request::Start { outputs: None }, Pending::Start))
    });

    b.on_set_desktop_policy(|mode| {
        let mode = if mode == 1 {
            DesktopMode::Auto
        } else {
            DesktopMode::Off
        };
        with_app(move |app| {
            app.monitor_command(Request::DesktopPolicy { mode }, Pending::DesktopPolicy)
        });
    });
    b.on_add_folder(|| with_app(App::add_folder));
    b.on_remove_folder(|path| with_app(move |app| app.remove_folder(&path)));
    b.on_rescan(|| with_app(App::rescan));
    b.on_prefetch_changed(|| with_app(App::prefetch_changed));
    b.on_language_chosen(|index| with_app(move |app| app.language_chosen(index)));
    b.on_reconnect(|| with_app(move |app| app.reconnect()));
    b.on_dismiss_toast(|id| with_app(move |app| app.dismiss_toast(id)));
    b.on_expand_toast(|id| with_app(move |app| app.expand_toast(id)));
    b.on_toasts_hovered(|hovered| with_app(move |app| app.toasts_hovered(hovered)));
    b.on_toast_collapsed(|id| {
        // The delegate can report a zero-height collapse during repeater layout.
        Timer::single_shot(Duration::ZERO, move || {
            with_app(move |app| app.toast_collapsed(id));
        });
    });
    b.on_page_changed(|page| with_app(move |app| app.page_changed(page)));
}

/// The machine-wide power fields of the settings page.
fn show_global_fields(b: &Backend<'_>, f: &view::GlobalFields) {
    b.set_idle_mode(f.idle.0);
    b.set_idle_fps(f.idle.1);
    b.set_idle_after(f.idle_after);
    b.set_locked_mode(f.locked.0);
    b.set_locked_fps(f.locked.1);
    b.set_battery_mode(f.battery.0);
    b.set_battery_fps(f.battery.1);
}

/// Ranges of the sliders and presets, from the protocol ([`wlr_gui::limits`]).
fn show_limits(b: &Backend<'_>) {
    let limits = wlr_gui::limits::UiLimits::get();
    let int = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    b.set_fps_min(int(*limits.fps.start()));
    b.set_reduce_fps_max(int(limits.reduce_fps_max));
    let choices: Vec<i32> = limits.idle_after_choices.into_iter().map(int).collect();
    b.set_idle_after_choices(ModelRc::from(Rc::new(VecModel::from(choices))));
}

#[cfg(test)]
mod card_grid_tests {
    use std::pin::Pin;

    use slint::private_unstable_api::re_exports::{
        ModelChangeListener, ModelChangeListenerContainer,
    };

    use super::*;

    #[derive(Default)]
    struct Listener {
        changed: RefCell<Vec<usize>>,
    }

    impl ModelChangeListener for Listener {
        fn row_changed(self: Pin<&Self>, row: usize) {
            self.changed.borrow_mut().push(row);
        }

        fn row_added(self: Pin<&Self>, _: usize, _: usize) {
            panic!("updating a card must preserve the model length");
        }

        fn row_removed(self: Pin<&Self>, _: usize, _: usize) {
            panic!("updating a card must preserve the model length");
        }

        fn reset(self: Pin<&Self>) {
            panic!("updating a card must preserve the repeater delegates");
        }
    }

    fn observe(model: &impl Model) -> Pin<Box<ModelChangeListenerContainer<Listener>>> {
        let listener = Box::pin(ModelChangeListenerContainer::<Listener>::default());
        model
            .model_tracker()
            .attach_peer(listener.as_ref().model_peer());
        listener
    }

    fn sample_cards() -> Vec<CardData> {
        (0..5)
            .map(|kind| CardData {
                kind,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn chunks_keep_card_order_and_allow_a_short_last_row() {
        let cards = VecModel::from(sample_cards());
        let chunks = chunk_cards(&cards, 2);
        let kinds: Vec<Vec<i32>> = chunks
            .iter()
            .map(|chunk| chunk.iter().map(|card| card.kind).collect())
            .collect();
        assert_eq!(kinds, [vec![0, 1], vec![2, 3], vec![4]]);
        assert_eq!(chunk_cards(&cards, 1).len(), 5);
        assert_eq!(chunk_cards(&cards, 6)[0].row_count(), 5);
        assert!(chunk_cards(&VecModel::default(), 2).is_empty());
    }

    #[test]
    fn rebuilding_publishes_new_rows_even_at_the_same_card_count() {
        let mut cards = CatalogCards::new(2);
        let initial = cards.replace(sample_cards());
        let filtered = cards.replace(sample_cards());
        let resized = cards.rebuild_grid(3);

        assert_ne!(initial.rows, filtered.rows);
        assert_eq!(initial.columns, 2);
        assert_eq!(initial.rows.row_count(), 3);
        assert_eq!(resized.columns, 3);
        assert_eq!(resized.rows.row_count(), 2);
        assert_eq!(resized.rows.row_data(1).unwrap().row_count(), 2);
    }

    #[test]
    fn updating_a_card_notifies_only_its_flat_and_chunk_rows() {
        let mut cards = CatalogCards::new(2);
        let grid = cards.replace(sample_cards());
        let outer = observe(&grid.rows);
        let flat = observe(cards.flat.as_ref());
        let chunks: Vec<_> = grid.rows.iter().collect();
        let listeners: Vec<_> = chunks.iter().map(observe).collect();

        let mut card = cards.flat.row_data(3).unwrap();
        card.active_on = "DP-1".into();
        cards.set_row_data(3, card.clone());
        cards.set_row_data(3, card.clone());

        assert_eq!(*flat.changed.borrow(), [3]);
        assert!(outer.changed.borrow().is_empty());
        assert!(listeners[0].changed.borrow().is_empty());
        assert_eq!(*listeners[1].changed.borrow(), [1]);
        assert!(listeners[2].changed.borrow().is_empty());
        assert_eq!(cards.flat.row_data(3).as_ref(), Some(&card));
        assert_eq!(chunks[1].row_data(1).as_ref(), Some(&card));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wlr_control::protocol::{
        DesktopPolicyStatus, OutputStatus, PowerPolicy, ProjectKind, PropertySchema, RejectedCode,
        SharedSupport, Support, Verdict, WallpaperCapabilities,
    };

    #[test]
    fn apply_stays_blocked_until_the_first_status_after_reconnect() {
        assert_eq!(apply_block_reason(true, true, false, 1, None, false), 0);
        assert_ne!(apply_block_reason(true, false, false, 1, None, false), 0);
    }

    #[test]
    fn apply_names_the_missing_browser_package_and_not_the_engine() {
        let blocked = |reason| {
            let compat = Compat::Unsupported { reason };
            apply_block_reason(true, true, false, 1, Some(&compat), false)
        };
        assert_eq!(blocked(compat::UnsupportedReason::BrowserPackage), 7);
        assert_eq!(blocked(compat::UnsupportedReason::Application), 3);
        for blames_the_project in [ErrorKey::PreflightFailed, ErrorKey::RestoreFailed] {
            assert_eq!(
                blames_the_project.without_browser_package(),
                ErrorKey::BrowserPackageMissing
            );
        }
        assert_eq!(
            ErrorKey::Conflict.without_browser_package(),
            ErrorKey::Conflict
        );
    }

    #[test]
    fn command_timeout_toast_depends_on_link_status() {
        let timeout = Failure {
            kind: FailureKind::TimedOut,
            code: None,
            rejection: None,
            message: "manager did not reply".into(),
            current: None,
            audio: None,
        };
        let pending = PendingRequest {
            action: Pending::Stop,
            watch: None,
            disconnected: None,
        };
        assert_eq!(
            command_failure_toast(&timeout, &pending, true),
            CommandToast::Error {
                code: 33,
                error: ErrorKey::CommandTimedOut
            }
        );
        assert_eq!(
            command_failure_toast(&timeout, &pending, false),
            CommandToast::Error {
                code: 13,
                error: ErrorKey::ManagerUnavailable
            }
        );

        let unavailable = Failure {
            kind: FailureKind::Unavailable,
            ..timeout
        };
        assert_eq!(
            command_failure_toast(&unavailable, &pending, true),
            CommandToast::Error {
                code: 13,
                error: ErrorKey::ManagerUnavailable
            }
        );
    }

    #[test]
    fn accepted_pending_apply_keeps_apply_blocked_and_shows_info() {
        use wlr_control::{client::ClientError, protocol::ErrorCode};

        const OUTPUT: &str = "DP-1";
        const LABEL: &str = "New wallpaper → DP-1";
        let old = Assignment::new(OUTPUT, "/w/old");
        let mut stale = status(6);
        stale.outputs.push(OutputStatus {
            name: OUTPUT.into(),
            connected: true,
            desired: Some(old.clone()),
            ..OutputStatus::default()
        });
        let views = [OutputView {
            name: OUTPUT.into(),
            info: None,
            status: Some(stale.outputs[0].clone()),
        }];
        let request = Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![Assignment::new(
                OUTPUT, "/w/new",
            )])
            .unwrap(),
            expected_assignment: Some(BTreeMap::from([(OUTPUT.into(), Some(old))])),
            wallpapers: BTreeMap::new(),
        };
        let begin = |feedback: &mut Feedback| {
            PendingRequest::new(
                Pending::Apply {
                    label: LABEL.into(),
                },
                &request,
                &views,
                feedback,
            )
        };
        let mut feedback = Feedback::default();
        let ticket = Ticket(1);
        let now = Instant::now();
        let mut pending = HashMap::from([(ticket, begin(&mut feedback))]);
        assert!(is_applying(&pending, &feedback));

        let late = Failure::from(ClientError::AcceptedPending {
            revision: 7,
            cause: Box::new(ClientError::ClosedBeforeReply),
        });
        let finished = pending.remove(&ticket).unwrap();
        assert_eq!(
            command_failure_toast(&late, &finished, true),
            CommandToast::Info {
                code: 34,
                arg: LABEL
            }
        );
        assert_eq!(
            command_failure_toast(
                &late,
                &PendingRequest {
                    action: Pending::Stop,
                    watch: None,
                    disconnected: None,
                },
                true
            ),
            CommandToast::Info { code: 35, arg: "" }
        );
        assert!(
            finished
                .finish_watch(&mut feedback, &Err(late), now)
                .is_empty()
        );
        assert!(feedback.snapshot(&stale).is_empty());
        assert!(
            is_applying(&pending, &feedback),
            "a second Apply would use the stale base"
        );

        assert_eq!(
            feedback.transaction(
                None,
                apply_truth::Transaction {
                    output: OUTPUT,
                    phase: TransactionPhase::Committed,
                    revision: 7,
                    message: None,
                    code: None,
                }
            ),
            [Notice::Applied {
                kind: Kind::Wallpaper,
                label: LABEL.into()
            }]
        );
        assert!(!is_applying(&pending, &feedback));

        let finished = begin(&mut feedback);
        let refused = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::Conflict),
            rejection: None,
            message: "the assignment changed".into(),
            current: None,
            audio: None,
        };
        assert_eq!(
            command_failure_toast(&refused, &finished, true),
            CommandToast::Error {
                code: 10,
                error: ErrorKey::Conflict
            }
        );
        assert!(
            finished
                .finish_watch(&mut feedback, &Err(refused), now)
                .is_empty()
        );
        assert!(!feedback.is_waiting(finished.watch.as_ref().unwrap().0));
        assert!(!is_applying(&pending, &feedback));
    }

    #[test]
    fn late_accepted_pending_after_disconnect_reports_unknown_without_waiting() {
        let label = "New wallpaper → DP-1";
        let mut feedback = Feedback::default();
        let batch = feedback.begin(label.into(), Kind::Wallpaper, ["DP-1".into()]);
        let request = Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![Assignment::new(
                "DP-1", "/w/new",
            )])
            .unwrap(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        };
        let pending_request = PendingRequest {
            action: Pending::Apply {
                label: label.into(),
            },
            watch: Some((batch, Sent::of(&request).unwrap())),
            disconnected: None,
        };
        let failure = Failure::from(wlr_control::client::ClientError::AcceptedPending {
            revision: 7,
            cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
        });
        // The watcher can disconnect before the command reports the missing result.
        let ticket = Ticket(1);
        let mut pending = HashMap::from([(ticket, pending_request)]);
        assert!(disconnect_requests(&mut pending, &mut feedback).is_empty());
        let finished = pending.remove(&ticket).unwrap();
        let commit = apply_truth::Transaction {
            output: "DP-1",
            phase: TransactionPhase::Committed,
            revision: 7,
            message: None,
            code: None,
        };
        assert!(feedback.transaction(None, commit).is_empty());
        assert_eq!(
            finished.finish_watch(&mut feedback, &Err(failure), Instant::now()),
            [Notice::Unknown {
                label: label.into()
            }]
        );
        assert!(feedback.pending_deadline(batch).is_none());
        assert!(!is_applying(&HashMap::new(), &feedback));
    }

    fn pending_apply(views: &[OutputView], feedback: &mut Feedback) -> PendingRequest {
        let request = Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![Assignment::new(
                "DP-1", "/w/new",
            )])
            .unwrap(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        };
        PendingRequest::new(
            Pending::Apply {
                label: "New wallpaper → DP-1".into(),
            },
            &request,
            views,
            feedback,
        )
    }

    #[test]
    fn assignment_needs_its_subscription_and_displays_a_late_unavailable_result() {
        let request = Request::set_assignment(Assignment::new("DP-1", "/w/new")).unwrap();
        let generation = Generation(7);
        assert_eq!(
            CommandScope::for_request(&request, Some(generation)),
            Some(CommandScope::Subscription(generation))
        );
        assert_eq!(CommandScope::for_request(&request, None), None);

        let mut feedback = Feedback::default();
        let ticket = Ticket(1);
        let mut pending = HashMap::from([(ticket, pending_apply(&[], &mut feedback))]);
        assert!(disconnect_requests(&mut pending, &mut feedback).is_empty());
        let finished = pending.remove(&ticket).unwrap();
        let failure = Failure {
            kind: FailureKind::Unavailable,
            code: None,
            rejection: None,
            message: "the wallpaper service closed the connection".into(),
            current: None,
            audio: None,
        };
        assert_eq!(
            finished.failure_toast(&failure, true),
            Some(CommandToast::Error {
                code: 13,
                error: ErrorKey::ManagerUnavailable,
            })
        );
        assert!(
            finished
                .finish_watch(&mut feedback, &Err(failure), Instant::now())
                .is_empty()
        );
        assert!(!is_applying(&pending, &feedback));
    }

    #[test]
    fn wallpaper_audio_needs_its_subscription() {
        let request = Request::SetWallpaperAudio {
            wallpaper: "/w/new".into(),
            audio: wlr_control::protocol::WallpaperAudio::default(),
            expected_audio: Some(wlr_control::protocol::WallpaperAudio::default()),
        };
        let generation = Generation(7);
        assert_eq!(
            CommandScope::for_request(&request, Some(generation)),
            Some(CommandScope::Subscription(generation))
        );
        assert_eq!(CommandScope::for_request(&request, None), None);
        assert_eq!(
            CommandScope::for_request(&Request::Pause { outputs: None }, None),
            Some(CommandScope::Independent)
        );
    }

    #[test]
    fn a_late_pending_reply_after_one_of_two_monitors_failed_still_reports_unknown() {
        const REVISION: u64 = 7;
        let mut feedback = Feedback::default();
        let ticket = Ticket(1);
        let view = |name: &str| OutputView {
            name: name.into(),
            info: None,
            status: Some(OutputStatus {
                name: name.into(),
                connected: true,
                ..OutputStatus::default()
            }),
        };
        let views = [view("DP-1"), view("DP-2")];
        let label = "New wallpaper → DP-1, DP-2";
        let request = Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![
                Assignment::new("DP-1", "/w/new"),
                Assignment::new("DP-2", "/w/new"),
            ])
            .unwrap(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        };
        let apply = PendingRequest::new(
            Pending::Apply {
                label: label.into(),
            },
            &request,
            &views,
            &mut feedback,
        );
        let mut pending = HashMap::from([(ticket, apply)]);
        let mut notices = feedback.transaction(
            None,
            apply_truth::Transaction {
                output: "DP-1",
                phase: TransactionPhase::Failed,
                revision: REVISION,
                message: Some("failed to start"),
                code: Some(RejectedCode::ActivationFailed),
            },
        );
        notices.extend(disconnect_requests(&mut pending, &mut feedback));
        let finished = pending.remove(&ticket).unwrap();
        let failure = Failure::from(wlr_control::client::ClientError::AcceptedPending {
            revision: REVISION,
            cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
        });
        notices.extend(finished.finish_watch(&mut feedback, &Err(failure), Instant::now()));
        let unknown = Notice::Unknown {
            label: label.to_owned(),
        };
        assert_eq!(
            notices.iter().filter(|notice| **notice == unknown).count(),
            1,
            "DP-2 has no outcome: {notices:?}"
        );
        assert!(notices.iter().any(|notice| matches!(
            notice,
            Notice::NotStarted { output, .. } if output == "DP-1"
        )));
    }

    #[test]
    fn early_failed_apply_and_late_pending_reply_only_report_the_failure() {
        const REVISION: u64 = 7;
        let mut feedback = Feedback::default();
        let ticket = Ticket(1);
        let views = [OutputView {
            name: "DP-1".into(),
            info: None,
            status: Some(OutputStatus {
                name: "DP-1".into(),
                connected: true,
                ..OutputStatus::default()
            }),
        }];
        let mut pending = HashMap::from([(ticket, pending_apply(&views, &mut feedback))]);
        let mut notices = feedback.transaction(
            None,
            apply_truth::Transaction {
                output: "DP-1",
                phase: TransactionPhase::Failed,
                revision: REVISION,
                message: Some("failed to start"),
                code: Some(RejectedCode::ActivationFailed),
            },
        );
        notices.extend(disconnect_requests(&mut pending, &mut feedback));
        // Another reconnect before Done cannot overwrite evidence for this ticket.
        notices.extend(disconnect_requests(&mut pending, &mut feedback));
        let finished = pending.remove(&ticket).unwrap();
        let failure = Failure::from(wlr_control::client::ClientError::AcceptedPending {
            revision: REVISION,
            cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
        });
        notices.extend(finished.finish_watch(&mut feedback, &Err(failure), Instant::now()));
        assert_eq!(
            notices,
            [Notice::NotStarted {
                output: "DP-1".into(),
                message: "failed to start".into(),
                code: Some(RejectedCode::ActivationFailed),
            }]
        );
        assert!(!is_applying(&pending, &feedback));
    }

    fn assert_no_applying_toast_after_early_failure(code: RejectedCode) {
        const REVISION: u64 = 7;
        let mut stale = status(REVISION - 1);
        let output = OutputStatus {
            name: "DP-1".into(),
            connected: true,
            desired: Some(Assignment::new("DP-1", "/w/old")),
            ..OutputStatus::default()
        };
        let views = [OutputView {
            name: output.name.clone(),
            info: None,
            status: Some(output.clone()),
        }];
        stale.outputs.push(output);
        let mut feedback = Feedback::default();
        let pending = pending_apply(&views, &mut feedback);
        let batch = pending.watch.as_ref().unwrap().0;

        let notices = feedback.transaction(
            Some(&stale),
            apply_truth::Transaction {
                output: "DP-1",
                phase: TransactionPhase::Failed,
                revision: REVISION,
                message: None,
                code: Some(code),
            },
        );
        if code == RejectedCode::Superseded {
            assert!(notices.is_empty());
        } else {
            assert!(matches!(notices.as_slice(), [Notice::NotStarted { .. }]));
        }
        assert!(
            feedback.is_waiting(batch),
            "the command has not reported Done"
        );

        let result = Err(Failure::from(
            wlr_control::client::ClientError::AcceptedPending {
                revision: REVISION,
                cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
            },
        ));
        assert!(
            pending
                .finish_watch(&mut feedback, &result, Instant::now())
                .is_empty()
        );
        assert!(feedback.snapshot(&stale).is_empty());
        assert!(!feedback.is_waiting(batch));

        let failure_toast = result
            .as_ref()
            .err()
            .map(|failure| command_failure_toast(failure, &pending, true));
        assert!(!matches!(
            done_info_toast(failure_toast.as_ref(), feedback.is_waiting(batch)),
            Some((34, _))
        ));
    }

    #[test]
    fn early_failed_apply_does_not_show_applying_toast() {
        assert_no_applying_toast_after_early_failure(RejectedCode::ActivationFailed);
    }

    #[test]
    fn early_superseded_apply_does_not_show_applying_toast() {
        assert_no_applying_toast_after_early_failure(RejectedCode::Superseded);
    }

    #[test]
    fn lost_result_releases_apply_retained_after_disconnect() {
        let mut feedback = Feedback::default();
        let apply = pending_apply(&[], &mut feedback);
        let batch = apply.watch.as_ref().unwrap().0;

        let ticket = Ticket(1);
        let mut pending = HashMap::from([(ticket, apply)]);
        assert!(disconnect_requests(&mut pending, &mut feedback).is_empty());
        assert!(!feedback.is_waiting(batch));
        assert!(is_applying(&pending, &feedback));

        let done = Err(Failure::from(
            wlr_control::client::ClientError::ResultLost {
                cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
            },
        ));
        let finished = pending.remove(&ticket).unwrap();
        assert!(
            finished
                .finish_watch(&mut feedback, &done, Instant::now())
                .is_empty()
        );
        assert!(!feedback.is_waiting(batch));
        assert!(!is_applying(&pending, &feedback));
    }

    fn status(revision: u64) -> Status {
        Status {
            wallpapers: Vec::new(),
            revision,
            durability_unknown: false,
            previous_owner_unconfirmed: false,
            last_error: None,
            desktop_policy: DesktopPolicyStatus {
                mode: DesktopMode::Off,
            },
            outputs: Vec::new(),
            settings: ManagerSettings::default(),
            config: None,
            installation: Default::default(),
            diagnostics: None,
        }
    }

    #[test]
    fn a_sent_settings_or_knob_edit_uses_the_conflict_base_on_the_next_edit() {
        use wlr_control::protocol::ErrorCode;
        use wlr_gui::{multi_knob::Change, precondition::Form};

        const OUTPUT: &str = "DP-1";
        let old = Assignment::new(OUTPUT, "/w/old");
        let mut current = Assignment::new(OUTPUT, "/w/current");
        current.preset = Some("/w/current-preset".into());
        let mut stale = status(11);
        stale.outputs.push(OutputStatus {
            name: OUTPUT.into(),
            connected: true,
            desired: Some(old.clone()),
            ..OutputStatus::default()
        });
        let views = [OutputView {
            name: OUTPUT.into(),
            info: None,
            status: Some(stale.outputs[0].clone()),
        }];
        let failure = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::Conflict),
            rejection: None,
            message: "the assignment changed".into(),
            current: Some(Box::new(current.clone())),
            audio: None,
        };

        for action in [
            Pending::Settings {
                output: OUTPUT.into(),
            },
            Pending::Knob {
                output: OUTPUT.into(),
            },
        ] {
            let is_knob = matches!(action, Pending::Knob { .. });
            let edit = |form: &mut Form, fps: u32| {
                if is_knob {
                    let kind = knobs::Kind::FrameRate;
                    let changes = [Change {
                        monitor: OUTPUT.into(),
                        value: f64::from(fps),
                    }];
                    let sources = knobs::sources_of(form, |_| None, |_| 100);
                    let request =
                        knobs::command(kind, &changes, &sources, Some(&stale), form.bases())
                            .unwrap();
                    form.committed(&knobs::edits(kind, &changes, &sources), &request);
                    request
                } else {
                    let edited = Settings {
                        fps,
                        ..form.loaded().unwrap().clone()
                    };
                    let edits = form.edits(&edited, &BTreeSet::new());
                    knobs::settings_command(Some(&stale), &edits, form.bases()).unwrap()
                }
            };

            let mut form = Form::default();
            form.fill(Some(&stale), &[OUTPUT.into()]);
            let first = edit(&mut form, 24);
            assert_eq!(
                first.expected_assignment().unwrap()[OUTPUT].as_ref(),
                Some(&old)
            );
            let mut feedback = Feedback::default();
            let pending = PendingRequest::new(action, &first, &views, &mut feedback);
            let (batch, _) = pending.watch.as_ref().unwrap();
            feedback.refused(*batch);
            assert_eq!(
                pending.form_failure(&failure, &mut form, Some(&stale)),
                FormFailure::Refilled
            );

            let next = edit(&mut form, 40);
            assert_eq!(
                next.expected_assignment().unwrap()[OUTPUT].as_ref(),
                Some(&current)
            );
            let assigned = assign::assignments_of(&next);
            assert_eq!(assigned[0].project, current.project);
            assert_eq!(assigned[0].preset, current.preset);
            assert_eq!(assigned[0].fps, Some(40));
        }
    }

    #[test]
    fn the_command_reply_cannot_replace_a_newer_status() {
        let mut current = None;
        assert!(update_status(&mut current, status(12)));
        let mut command_status = status(11);
        command_status.settings.shared_processes = Some(false);
        assert!(!update_status(&mut current, command_status));
        assert_eq!(current, Some(status(12)));
        // A newly established connection starts with an empty status slot.
        current = None;
        assert!(update_status(&mut current, status(1)));
        assert_eq!(current, Some(status(1)));
    }

    #[test]
    fn destructive_done_after_reconnect_releases_only_its_ticket() {
        let remove = Ticket(1);
        let stop = Ticket(2);
        let removed = OutputSet::one("DP-2").unwrap();
        let stopped = OutputSet::one("DP-1").unwrap();
        let remove_request = || Request::RemoveAssignment {
            outputs: removed.clone(),
        };
        let mut actions = Gate::default();
        let mut confirm = ForgetConfirm::default();
        assert_eq!(
            actions.start(remove_request(), |_| Some(remove)),
            Start::Sent(remove)
        );
        let mut pending = HashMap::from([(
            remove,
            PendingRequest {
                action: Pending::Remove {
                    output: "DP-2".into(),
                },
                watch: None,
                disconnected: None,
            },
        )]);

        // Offline discards the pending request while its monitor stays reserved.
        confirm.link_offline();
        assert!(disconnect_requests(&mut pending, &mut Feedback::default()).is_empty());
        assert!(pending.is_empty());
        assert!(actions.busy(Some(removed.as_slice())));

        // The new generation can send Stop for a different monitor.
        let reconnected = Some(Generation(3));
        assert_eq!(
            actions.start(
                Request::Stop {
                    outputs: Some(stopped.clone())
                },
                |_| Some(stop)
            ),
            Start::Sent(stop)
        );
        pending.insert(
            stop,
            PendingRequest {
                action: Pending::Stop,
                watch: None,
                disconnected: None,
            },
        );
        let done = LinkEvent::Done {
            ticket: remove,
            kind: "remove-assignment",
            result: Ok(Reply::Accepted {
                revision: 2,
                status: status(2),
            }),
        };
        assert!(current_link_event(reconnected, &done));
        let LinkEvent::Done { ticket, result, .. } = done else {
            unreachable!();
        };
        let mut synced = false;
        let finished = DoneState {
            pending: &mut pending,
            manager_edit: None,
            monitor_actions: &mut actions,
            forget_confirm: &mut confirm,
            forget_deadline: Instant::now() + MANAGER_EDIT_PENDING_LIMIT,
        }
        .take_pending(
            ticket,
            result.as_ref().map(|_| ()),
            || panic!("a monitor action does not check the settings generation"),
            |_, actions, read_forget_status| {
                assert!(!read_forget_status);
                assert!(!actions.busy(Some(removed.as_slice())));
                assert!(actions.busy(Some(stopped.as_slice())));
                synced = true;
            },
        );
        assert!(finished.is_none(), "Offline removed the pending request");
        assert!(synced);
        assert_eq!(
            actions.start(remove_request(), |_| Some(Ticket(3))),
            Start::Sent(Ticket(3))
        );
        assert!(actions.busy(Some(stopped.as_slice())));
        assert!(pending.contains_key(&stop));
    }

    #[test]
    fn stale_manager_edit_done_releases_a_matching_monitor_ticket_before_filtering() {
        let ticket = Ticket(1);
        let outputs = OutputSet::one("DP-2").unwrap();
        let mut actions = Gate::default();
        let mut confirm = ForgetConfirm::default();
        assert_eq!(
            actions.start(
                Request::RemoveAssignment {
                    outputs: outputs.clone()
                },
                |_| Some(ticket)
            ),
            Start::Sent(ticket)
        );
        // Tickets are normally unique. Use a match to exercise release on the
        // generation early return, with a pending entry still in the map.
        let mut pending = HashMap::from([(
            ticket,
            PendingRequest {
                action: Pending::ManagerSwitch,
                watch: None,
                disconnected: None,
            },
        )]);
        let synced = std::cell::Cell::new(false);
        let finished = DoneState {
            pending: &mut pending,
            manager_edit: Some(ticket),
            monitor_actions: &mut actions,
            forget_confirm: &mut confirm,
            forget_deadline: Instant::now() + MANAGER_EDIT_PENDING_LIMIT,
        }
        .take_pending(
            ticket,
            Ok(()),
            || {
                assert!(synced.get(), "sync must precede the generation check");
                false
            },
            |_, actions, read_forget_status| {
                assert!(!read_forget_status);
                assert!(!actions.busy(Some(outputs.as_slice())));
                synced.set(true);
            },
        );
        assert!(finished.is_none());
        assert!(pending.contains_key(&ticket), "Offline settles the queue");
        assert!(!actions.busy(Some(outputs.as_slice())));
    }

    #[test]
    fn queue_monitor_command_reserves_outputs_across_buttons_only_when_sent() {
        let mut actions = Gate::default();
        let first = OutputSet::one("DP-1").unwrap();
        let second = OutputSet::one("DP-2").unwrap();
        let stop = |outputs| Request::Stop { outputs };
        let remove_first = || Request::RemoveAssignment {
            outputs: first.clone(),
        };

        assert_eq!(
            queue_monitor_command(&mut actions, true, stop(Some(first.clone())), |_| Some(
                Ticket(1)
            )),
            Start::Sent(Ticket(1))
        );
        assert_eq!(
            queue_monitor_command(&mut actions, true, stop(None), |_| panic!(
                "Stop all overlaps DP-1"
            )),
            Start::Ignored
        );
        assert_eq!(
            queue_monitor_command(&mut actions, true, remove_first(), |_| panic!(
                "Remove overlaps Stop"
            )),
            Start::Ignored
        );
        assert_eq!(
            queue_monitor_command(&mut actions, true, stop(Some(second.clone())), |_| Some(
                Ticket(2)
            )),
            Start::Sent(Ticket(2))
        );
        assert!(actions.busy(Some(first.as_slice())));
        assert!(actions.busy(Some(second.as_slice())));

        let third = OutputSet::one("DP-3").unwrap();
        assert_eq!(
            queue_monitor_command(&mut actions, false, stop(Some(third.clone())), |_| panic!(
                "offline"
            )),
            Start::NotSent
        );
        assert!(!actions.busy(Some(third.as_slice())));
    }

    #[test]
    fn pending_forget_done_requests_status_and_blocks_retry() {
        let output = "DP-2".to_owned();
        let ticket = Ticket(1);
        let mut actions = Gate::default();
        let mut confirm = ForgetConfirm::default();
        confirm.ask(&[(output.clone(), false)]).unwrap().unwrap();
        let request = confirm.confirm(|_| false).unwrap().unwrap();
        confirm.record_start(queue_monitor_command(&mut actions, true, request, |_| {
            Some(ticket)
        }));
        let mut pending = HashMap::from([(
            ticket,
            PendingRequest {
                action: Pending::Forget {
                    outputs: vec![output],
                },
                watch: None,
                disconnected: None,
            },
        )]);
        let failure = Failure {
            kind: FailureKind::Pending { revision: 12 },
            code: None,
            rejection: None,
            message: "no final reply".into(),
            current: None,
            audio: None,
        };
        let deadline = Instant::now() + MANAGER_EDIT_PENDING_LIMIT;
        let mut read_requested = false;
        let finished = DoneState {
            pending: &mut pending,
            manager_edit: None,
            monitor_actions: &mut actions,
            forget_confirm: &mut confirm,
            forget_deadline: deadline,
        }
        .take_pending(
            ticket,
            Err(&failure),
            || panic!("Forget does not check the settings generation"),
            |confirm, actions, read| {
                read_requested = read;
                assert!(!actions.busy(None));
                assert!(!confirm.is_sending());
                assert!(confirm.result_unknown());
                assert_eq!(confirm.error(), Some(ErrorKey::ResultLost));
            },
        );
        assert!(finished.is_some());
        assert!(pending.is_empty());
        assert!(read_requested);
        assert_eq!(confirm.next_deadline(), Some(deadline));
        assert_eq!(confirm.confirm(|_| false), Ok(None));
    }

    #[test]
    fn late_reads_cannot_affect_the_new_subscription() {
        let previous = Generation(1);
        let connected = Some(Generation(3));
        let mut stale = status(100);
        stale.settings.pointer = Some(false);
        let late_status = LinkEvent::StatusRead {
            ticket: Ticket(1),
            generation: previous,
            status: Some(stale),
        };
        assert!(!current_link_event(None, &late_status), "offline");
        let mut current = None;
        assert!(update_status(&mut current, status(1)), "new subscription");
        if current_link_event(connected, &late_status)
            && let LinkEvent::StatusRead {
                status: Some(status),
                ..
            } = late_status
        {
            update_status(&mut current, status);
        }
        assert_eq!(current, Some(status(1)));
        assert!(update_status(&mut current, status(2)));
        assert_eq!(current, Some(status(2)));
        assert!(!current_link_event(
            connected,
            &LinkEvent::Outputs {
                generation: previous,
                outputs: vec![],
            }
        ));
        assert!(current_link_event(
            connected,
            &LinkEvent::StatusRead {
                ticket: Ticket(2),
                generation: Generation(3),
                status: Some(status(3)),
            }
        ));
    }

    #[test]
    fn a_power_edit_preserves_the_shared_switch_while_its_reply_is_pending() {
        let current = ManagerSettings::default();
        let power = ManagerPower {
            battery: Some(PowerPolicy::OFF),
            ..Default::default()
        };
        let shared_edit = ManagerEdit::SharedProcesses(false);
        let power_edit = ManagerEdit::Power(power.clone());
        let shared = settings_with_edits(&current, [&shared_edit]);
        assert_eq!(shared.shared_processes, Some(false));
        let both = settings_with_edits(&current, [&shared_edit, &power_edit]);
        assert_eq!(both.shared_processes, Some(false));
        assert_eq!(both.power, Some(power.clone()));
        let Request::SetSettings { manager } = power_edit.request(&shared) else {
            panic!("expected set-settings");
        };
        assert_eq!(
            manager, both,
            "the power command follows the accepted switch"
        );
        let Request::SetSettings { manager } = power_edit.request(&current) else {
            panic!("expected set-settings");
        };
        assert!(
            manager.shared_processes_or_default(),
            "a rolled-back switch stays rolled back"
        );
        assert_eq!(
            settings_with_edits(&current, [&power_edit, &shared_edit]).power,
            Some(power),
        );
    }

    #[test]
    fn next_manager_edit_waits_for_status_that_includes_the_pending_save() {
        const REVISION: u64 = 7;
        let now = Instant::now();
        let stale = status(REVISION - 1);
        let mut queue = ManagerEditQueue::default();
        queue.edits.extend([
            ManagerEdit::SharedProcesses(false),
            ManagerEdit::Pointer(false),
        ]);

        let Some((Request::SetSettings { manager }, Pending::ManagerSwitch)) =
            queue.next_request(Some(&stale), now)
        else {
            panic!("expected the shared-processes edit");
        };
        assert_eq!(manager.shared_processes, Some(false));
        assert!(manager.pointer_or_default());
        let ticket = Ticket(1);
        queue.in_flight = Some(ticket);
        assert!(queue.next_request(Some(&stale), now).is_none());

        let done = Err(Failure::from(
            wlr_control::client::ClientError::AcceptedPending {
                revision: REVISION,
                cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
            },
        ));
        assert!(queue.complete(ticket, &done, now));
        assert!(
            queue.next_request(Some(&stale), now).is_none(),
            "the pointer edit must wait for the saved shared-processes value"
        );

        let fresh = Status {
            revision: REVISION,
            settings: manager,
            ..stale
        };
        let Some((Request::SetSettings { manager }, Pending::ManagerSwitch)) =
            queue.next_request(Some(&fresh), now)
        else {
            panic!("expected the pointer edit once the save is visible");
        };
        assert_eq!(manager.shared_processes, Some(false));
        assert_eq!(manager.pointer, Some(false));
    }

    #[test]
    fn manager_edit_deadline_reads_status_before_discarding_unconfirmed_edits() {
        let now = Instant::now();
        let current = status(6);
        let ticket = Ticket(1);
        let mut queue = ManagerEditQueue {
            edits: VecDeque::from([
                ManagerEdit::SharedProcesses(false),
                ManagerEdit::Pointer(false),
            ]),
            in_flight: Some(ticket),
            ..Default::default()
        };
        let done = Err(Failure {
            kind: FailureKind::Pending { revision: 7 },
            code: None,
            rejection: None,
            message: String::new(),
            current: None,
            audio: None,
        });
        assert!(queue.complete(ticket, &done, now));
        let deadline = now + MANAGER_EDIT_PENDING_LIMIT;
        let before_deadline = deadline - Duration::from_millis(1);
        assert!(
            queue
                .next_request(Some(&current), before_deadline)
                .is_none()
        );
        let shown = settings_with_edits(&current.settings, &queue.edits);
        assert_eq!(shown.shared_processes, Some(false));
        assert_eq!(shown.pointer, Some(false));

        assert!(queue.start_status_read().is_none(), "before the deadline");
        assert!(queue.next_request(Some(&current), deadline).is_none());
        assert_eq!(queue.start_status_read(), Some(ticket));
        assert!(queue.start_status_read().is_none(), "only one read");

        assert!(
            queue.next_request(Some(&current), deadline).is_none(),
            "stale read"
        );
        assert_eq!(
            queue.finish_status_read(ticket),
            Some(ManagerEditLoss::UnknownWithUnsent)
        );
        assert_eq!(
            queue.effective_settings(&current.settings),
            current.settings
        );
        assert!(queue.awaiting_status.is_none());
        assert!(queue.edits.is_empty());
        assert!(
            queue.next_request(Some(&current), deadline).is_none(),
            "discarded edits must not be sent"
        );
    }

    #[test]
    fn new_manager_edit_uses_current_revision_after_an_unconfirmed_save() {
        use wlr_control::{client::ClientError, protocol::ManagerAudio};

        const REVISION: u64 = 7;
        let now = Instant::now();
        let deadline = now + MANAGER_EDIT_PENDING_LIMIT;
        let mut current = Some(status(REVISION - 2));
        let initial_settings = &current.as_ref().unwrap().settings;
        let mut queue = ManagerEditQueue::default();
        queue.enqueue(ManagerEdit::SharedProcesses(false), initial_settings);
        assert!(queue.next_request(current.as_ref(), now).is_some());
        let ticket = Ticket(1);
        queue.in_flight = Some(ticket);
        queue.enqueue(
            ManagerEdit::Power(ManagerPower {
                battery: Some(PowerPolicy::PAUSE),
                ..Default::default()
            }),
            initial_settings,
        );
        let mut snapshot = status(REVISION - 1);
        snapshot.settings.power = Some(ManagerPower {
            battery: Some(PowerPolicy::reduce(12)),
            ..Default::default()
        });
        snapshot.settings.audio = Some(ManagerAudio {
            automute: Some(false),
        });
        let done = Err(Failure::from(ClientError::AcceptedPending {
            revision: REVISION,
            cause: Box::new(ClientError::ClosedBeforeReply),
        }));
        assert!(queue.complete(ticket, &done, now));

        assert!(queue.next_request(current.as_ref(), deadline).is_none());
        assert_eq!(queue.start_status_read(), Some(ticket));
        assert!(update_status(&mut current, snapshot.clone()));
        assert!(queue.next_request(current.as_ref(), deadline).is_none());
        assert_eq!(
            queue.finish_status_read(ticket),
            Some(ManagerEditLoss::UnknownWithUnsent)
        );
        assert!(queue.edits.is_empty());

        for seconds in [1, 2] {
            assert!(update_status(&mut current, snapshot.clone()));
            assert!(
                queue
                    .next_request(current.as_ref(), deadline + Duration::from_secs(seconds))
                    .is_none(),
                "same-revision snapshots must not replay discarded edits"
            );
            assert_eq!(
                queue.effective_settings(&current.as_ref().unwrap().settings),
                snapshot.settings
            );
        }

        let current = current.as_ref().unwrap();
        queue.enqueue(ManagerEdit::Pointer(false), &current.settings);
        let Some((Request::SetSettings { manager }, Pending::ManagerSwitch)) =
            queue.next_request(Some(current), deadline + Duration::from_secs(2))
        else {
            panic!("expected the new pointer edit at revision R−1");
        };
        assert_eq!(
            manager,
            ManagerSettings {
                pointer: Some(false),
                ..snapshot.settings
            }
        );
        assert_eq!(queue.edits.len(), 1);
    }

    #[test]
    fn fresh_deadline_status_advances_machine_settings_without_losing_the_first_edit() {
        let now = Instant::now();
        let stale = status(6);
        let ticket = Ticket(1);
        let mut queue = ManagerEditQueue {
            edits: VecDeque::from([
                ManagerEdit::SharedProcesses(false),
                ManagerEdit::Pointer(false),
            ]),
            in_flight: Some(ticket),
            ..Default::default()
        };
        let pending = Err(Failure::from(
            wlr_control::client::ClientError::AcceptedPending {
                revision: 7,
                cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
            },
        ));
        assert!(queue.complete(ticket, &pending, now));
        let deadline = now + MANAGER_EDIT_PENDING_LIMIT;
        assert!(queue.next_request(Some(&stale), deadline).is_none());
        assert_eq!(queue.start_status_read(), Some(ticket));
        let mut fresh = status(7);
        fresh.settings.shared_processes = Some(false);
        let Some((Request::SetSettings { manager }, Pending::ManagerSwitch)) =
            queue.next_request(Some(&fresh), deadline)
        else {
            panic!("expected the pointer edit after the fresh read");
        };
        assert_eq!(manager.shared_processes, Some(false));
        assert_eq!(manager.pointer, Some(false));
        assert_eq!(queue.finish_status_read(ticket), None);
    }

    #[test]
    fn disconnect_reports_unsent_and_unknown_machine_settings_and_clears_the_wait() {
        let now = Instant::now();
        let ticket = Ticket(1);
        let mut queue = ManagerEditQueue::default();
        let current = status(6);
        assert_eq!(queue.disconnected(), None);
        queue.enqueue(ManagerEdit::Pointer(false), &current.settings);
        assert_eq!(queue.disconnected(), Some(ManagerEditLoss::Unsent));
        queue.enqueue(ManagerEdit::Pointer(false), &current.settings);
        queue.in_flight = Some(ticket);
        assert_eq!(queue.disconnected(), Some(ManagerEditLoss::Unknown));
        queue.enqueue(ManagerEdit::SharedProcesses(false), &current.settings);
        queue.in_flight = Some(ticket);
        queue.enqueue(ManagerEdit::Pointer(false), &current.settings);
        let pending = Err(Failure::from(
            wlr_control::client::ClientError::AcceptedPending {
                revision: 7,
                cause: Box::new(wlr_control::client::ClientError::ClosedBeforeReply),
            },
        ));
        assert!(queue.complete(ticket, &pending, now));
        assert!(
            queue
                .next_request(Some(&current), now + MANAGER_EDIT_PENDING_LIMIT)
                .is_none()
        );
        assert_eq!(queue.start_status_read(), Some(ticket));
        assert_eq!(
            queue.disconnected(),
            Some(ManagerEditLoss::UnknownWithUnsent)
        );
        assert_eq!(
            queue.finish_status_read(ticket),
            None,
            "late deadline answer"
        );
        let mut new_status = status(1);
        new_status.settings.shared_processes = Some(false);
        assert!(
            queue.next_request(Some(&new_status), now).is_none(),
            "no replay"
        );
        assert_eq!(
            queue.effective_settings(&new_status.settings),
            new_status.settings
        );
    }

    #[test]
    fn the_visible_switch_value_makes_the_second_click_cancel_an_unsent_edit() {
        let current = status(1);
        let mut queue = ManagerEditQueue::default();
        queue.enqueue(ManagerEdit::SharedProcesses(false), &current.settings);
        queue.in_flight = Some(Ticket(1));
        let before = queue.effective_settings(&current.settings);
        queue.enqueue(
            ManagerEdit::Pointer(!before.pointer_or_default()),
            &current.settings,
        );
        let shown = queue.effective_settings(&current.settings);
        assert!(
            !shown.pointer_or_default(),
            "the first click is visible while queued"
        );
        queue.enqueue(
            ManagerEdit::Pointer(!shown.pointer_or_default()),
            &current.settings,
        );
        let shown = queue.effective_settings(&current.settings);
        assert!(
            shown.pointer_or_default(),
            "the second click restores the switch"
        );
        assert!(!shown.shared_processes_or_default());
        assert_eq!(queue.edits.len(), 1, "only the already sent edit remains");

        let mut fields = view::global_fields_of(&ManagerPower::default());
        let original = view::global_power_from(&fields);
        fields.idle_after += 60;
        queue.enqueue(
            ManagerEdit::Power(view::global_power_from(&fields)),
            &current.settings,
        );
        let shown = queue.effective_settings(&current.settings);
        assert_eq!(
            view::global_fields_of(&shown.power.unwrap()).idle_after,
            fields.idle_after
        );
        queue.enqueue(ManagerEdit::Power(original), &current.settings);
        assert_eq!(queue.edits.len(), 1, "power rules restored before sending");
    }

    fn launch_entry(title: &str) -> CatalogEntry {
        let dir = PathBuf::from(title);
        let json = serde_json::json!({"type": "scene", "title": title});
        CatalogEntry {
            meta: wlr_gui::catalog::project::parse_project(&dir, json.to_string().as_bytes())
                .unwrap(),
            dir,
            source: scan::EntrySource::Workshop,
            added: 0,
            stamp: scan::Stamp {
                mtime_ns: 0,
                size: 0,
            },
            base: None,
        }
    }

    #[test]
    fn deferred_cli_apply_keeps_its_project_and_monitor_choice() {
        let mut entries = [launch_entry("Aurora"), launch_entry("Beach")];
        let mut by_name = LaunchApply::capture(Some("aurora".into()), Some(&entries[1]), true);
        assert_eq!(by_name.resolve(&entries, &[1, 0]), Some(0));
        let by_current = LaunchApply::capture(None, Some(&entries[0]), false);
        // A rescan shifts the indices, and the user selects Beach while waiting.
        entries.swap(0, 1);
        assert_eq!(by_name.entry(&entries), Some(1));
        assert_eq!(by_current.entry(&entries), Some(1));
        assert!(by_name.all_monitors);
        assert!(!by_current.all_monitors);
        assert_eq!(by_name.entry(&entries[..1]), None, "removed target");
    }

    #[test]
    fn missing_or_failed_cli_selection_cannot_fall_back_to_the_visible_card() {
        let entries = [launch_entry("Beach")];
        let mut missing = LaunchApply::capture(Some("Aurora".into()), Some(&entries[0]), false);
        assert_eq!(missing.resolve(&entries, &[0]), None);
        assert_eq!(missing.entry(&entries), None);
        assert_eq!(missing.selector.as_deref(), Some("Aurora"));

        let mut failed = LaunchApply::capture(Some("Beach".into()), None, false);
        assert_eq!(failed.resolve(&entries, &[0]), Some(0));
        failed.inspection = LaunchInspection::Pending(Ticket(2));
        let failure = Err(Failure::from(
            wlr_control::client::ClientError::ClosedBeforeReply,
        ));
        assert!(
            !failed.inspection_failed(Some(Ticket(1)), &failure),
            "another check"
        );
        assert!(
            failed.inspection_failed(Some(Ticket(2)), &failure),
            "report this request"
        );
        assert!(!matches!(failed.inspection, LaunchInspection::Ready(_)));
        assert_eq!(failed.selector.as_deref(), Some("Beach"));
    }

    /// The default is not written, and the duration set elsewhere stays.
    #[test]
    fn recent_edit_changes_only_the_number() {
        let current = ManagerSettings {
            pointer: Some(false),
            recent: Some(RecentWallpapers {
                keep: Some(12),
                for_s: Some(3600),
            }),
            ..ManagerSettings::default()
        };
        let edited = |settings: &ManagerSettings, keep| {
            let edit = ManagerEdit::Recent(keep);
            assert!(!edit.already_shown(settings));
            let Request::SetSettings { manager } = edit.request(settings) else {
                panic!("expected set-settings");
            };
            assert!(edit.already_shown(&manager));
            manager
        };
        let default = edited(&current, RecentWallpapers::DEFAULT_KEEP);
        assert_eq!(default.pointer, Some(false));
        assert_eq!(
            default.recent,
            Some(RecentWallpapers {
                keep: None,
                for_s: Some(3600)
            })
        );
        let none = edited(&ManagerSettings::default(), 0);
        assert_eq!(none.recent.unwrap().keep, Some(0));
        assert_eq!(edited(&none, 8).recent, None);
    }

    #[test]
    fn refused_manager_edit_advances_immediately() {
        let now = Instant::now();
        let current = status(6);
        let ticket = Ticket(1);
        let mut queue = ManagerEditQueue {
            edits: VecDeque::from([
                ManagerEdit::SharedProcesses(false),
                ManagerEdit::Pointer(false),
            ]),
            in_flight: Some(ticket),
            ..Default::default()
        };
        let done = Err(Failure {
            kind: FailureKind::Refused,
            code: None,
            rejection: None,
            message: String::new(),
            current: None,
            audio: None,
        });
        assert!(queue.complete(ticket, &done, now));

        let Some((Request::SetSettings { manager }, Pending::ManagerSwitch)) =
            queue.next_request(Some(&current), now)
        else {
            panic!("expected the pointer edit immediately after refusal");
        };
        assert_eq!(manager.shared_processes, current.settings.shared_processes);
        assert_eq!(manager.pointer, Some(false));
        assert_eq!(
            settings_with_edits(&current.settings, &queue.edits),
            manager
        );
    }

    #[test]
    fn pointer_switch_sends_only_the_off_value() {
        let current = ManagerSettings {
            shared_processes: Some(false),
            ..Default::default()
        };
        let off = ManagerEdit::Pointer(false).request(&current);
        let wire = serde_json::to_value(&off).unwrap();
        assert_eq!(wire["manager"]["pointer"], false);
        let Request::SetSettings { manager } = off else {
            panic!("expected set-settings");
        };
        assert_eq!(manager.pointer, Some(false));
        assert_eq!(manager.shared_processes, Some(false));
        let on = ManagerEdit::Pointer(true).request(&manager);
        let wire = serde_json::to_value(&on).unwrap();
        assert!(wire["manager"].get("pointer").is_none());
        let Request::SetSettings { manager } = on else {
            panic!("expected set-settings");
        };
        assert_eq!(manager, current);
    }

    #[test]
    fn switching_the_selection_does_not_retarget_a_rate_gesture() {
        use wlr_gui::knobs::{Kind, Ranges, Row, Source};
        use wlr_gui::precondition::Form;

        let mut st = status(1);
        st.outputs = ["DP-1", "DP-2"]
            .into_iter()
            .map(|name| OutputStatus {
                name: name.into(),
                connected: true,
                desired: Some(Assignment::new(name, "/w/scene")),
                ..OutputStatus::default()
            })
            .collect();
        let source = |name: &str| Source {
            name: name.into(),
            settings: Settings::default(),
            refresh_mhz: None,
            rate: 100,
        };
        let scale = Kind::Rate.scale(&Ranges::default()).unwrap();
        let colors = BTreeMap::new();
        let mut row = Row::new(Kind::Rate, scale.clone(), 300.0, &[source("DP-1")], &colors);
        let x = row.view().knobs[0].view.x;
        assert!(row.press(x, 0.0));
        row.move_to(x + 60.0);
        row.update(scale, &[source("DP-1"), source("DP-2")], &colors);
        let changes = row.release().unwrap();
        let mut form = Form::default();
        form.fill(Some(&st), &["DP-2".to_owned()]);
        let request = knobs::command(
            Kind::Rate,
            &changes,
            &[source("DP-2")],
            Some(&st),
            form.bases(),
        )
        .unwrap();
        let Request::SetAssignment { assignments, .. } = request else {
            panic!("expected set-assignment");
        };
        assert_eq!(
            assignments
                .outputs()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["DP-1"]
        );
        assert!(assignments.get("DP-1").unwrap().playback_rate.is_some());
    }

    #[test]
    fn assigned_wallpaper_inspect_drives_the_file_value_and_its_condition() {
        let mut assigned = Assignment::new("DP-1", "/w/scene");
        assigned.preset = Some("/w/preset".into());
        let views = [OutputView {
            name: assigned.output.clone(),
            info: None,
            status: Some(OutputStatus {
                desired: Some(assigned.clone()),
                ..OutputStatus::default()
            }),
        }];
        let project = Path::new("/w/scene");
        let assignment = inspected_assignment(&views, project).unwrap();
        assert!(assignment.properties.is_empty());
        let request = assigned_inspect_job(project, assignment).request();
        assert_eq!(
            request,
            Request::Inspect {
                project: None,
                output: Some("DP-1".into()),
                dependencies: vec![],
                assets: None,
            }
        );
        assert!(inspected_assignment(&views, Path::new("/w/unassigned")).is_none());

        let schemas: Vec<PropertySchema> = serde_json::from_value(serde_json::json!([
            {
                "name": "clip", "kind": "file", "options": [],
                "editable": null, "file_type": "video", "mode": null,
                "default": {"type": "file", "value": "a"},
                "value": {"type": "file", "value": "b"}, "source": "preset"
            }, {
                "name": "dependent", "kind": "bool", "options": [],
                "editable": null, "file_type": null, "mode": null,
                "condition": "clip.value == 'b'"
            }
        ]))
        .unwrap();
        let list = |schemas: &[PropertySchema]| {
            let props = properties::from_schemas(schemas);
            let values = properties::values_by_name(&props);
            let dependent = props.iter().find(|p| p.name == "dependent").unwrap();
            (
                values["clip"].clone(),
                properties::is_visible(dependent, &values),
            )
        };
        let mut base = schemas.clone();
        base[0].value = None;
        base[0].source = None;
        assert_eq!(list(&base), (serde_json::json!("a"), false));
        let mut details = AssignedDetails {
            project: project.to_path_buf(),
            assignment: assigned,
            inspection: EffectiveInspect::Loading(Ticket(2)),
        };
        let reply = Inspect {
            kind: ProjectKind::Scene,
            title: None,
            verdict: Verdict::Supported {},
            properties: schemas,
            preset: Some("/w/preset".into()),
            capabilities: WallpaperCapabilities {
                playback_rate: PlaybackRateSupport::Supported {
                    min: 0.25,
                    max: 4.0,
                    step: 0.01,
                },
                audio: Support::Supported {},
                audio_reactive: Support::Supported {},
                pointer: Support::Supported {},
                shared: SharedSupport::Supported {},
                fit: wlr_control::protocol::FitSupport::Supported { modes: vec![] },
            },
        };
        assert!(!details.receive(Ticket(1), Ok(Box::new(reply.clone()))));
        assert!(details.receive(Ticket(2), Ok(Box::new(reply))));
        assert_eq!(
            list(&details.ready().unwrap().properties),
            (serde_json::json!("b"), true)
        );
    }
}
