//! Versioned private configuration and crash-safe replacement for the user manager.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use self::shared::SharedConfig;
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags};
use serde_json::{Map, Value, json};
use wlr_control::protocol::{self as wire, FPS_RANGE, MAX_OUTPUT_NAME_BYTES, MAX_OUTPUTS};

/// Private config/state has an explicit small bound independent of asset budgets.
pub(crate) const MAX_BYTES: usize = 1 << 20;
/// Boot Store (`manager.json`) schema. It holds current-version configs (with
/// `wallpapers`) and structured failures.
pub(crate) const STORE_VERSION: u64 = 6;
pub(crate) const BOOT_STORE_FILE: &str = "manager.json";
pub(crate) const DESKTOP_POLICY_FILE: &str = "desktop-policy.json";
pub(crate) const DESKTOP_POLICY_MAX_BYTES: usize = 4096;
pub(crate) const INTENT_FILE: &str = "intent.json";
pub(crate) const OUTPUTS_FILE: &str = "outputs.json";
pub(crate) const SERVICE_EPOCH_FILE: &str = "service-epoch.json";
pub(crate) const SERVICE_EPOCH_MAX_BYTES: usize = MAX_BYTES * 3;
pub(crate) const TOPOLOGY_REFUSALS_FILE: &str = "topology-refusals.json";

/// One saved failure of a boot Store with a non-empty diagnostic of at most 4096 bytes.
pub(crate) fn saved_failure(value: &Value) -> Result<wlr_control::protocol::Problem> {
    let problem: wlr_control::protocol::Problem =
        serde_json::from_value(value.clone()).context("invalid saved failure")?;
    let message = problem.message.as_deref().unwrap_or_default();
    ensure!(
        !message.is_empty() && message.len() <= wlr_control::protocol::MAX_PROBLEM_MESSAGE_BYTES,
        "invalid failure diagnostic"
    );
    Ok(problem)
}

/// Config schema with `manager.shared_processes` (decision `shared/auto-topology`).
pub(crate) const SHARED_PROCESSES_VERSION: u64 =
    wlr_control::protocol::SHARED_PROCESSES_VERSION as u64;
/// The only desired schema this release reads and writes.
pub(crate) const CURRENT_VERSION: u64 = wlr_control::protocol::DESIRED_VERSION as u64;
/// User property values per assignment; project definitions are bounded at 4096.
const MAX_USER_PROPERTIES: usize = 4096;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Sound of one wallpaper, shared by every output that shows it (decision
/// `audio/sound-belongs-to-wallpaper`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WallpaperAudio {
    pub volume: u8,
    pub mute: bool,
    pub sink: Option<String>,
    /// Sound analysis for audio-reactive wallpapers, on by default.
    pub analysis: bool,
    /// Output monitor the analysis reads. `None` selects `default-monitor`.
    pub source: Option<String>,
}

impl Default for WallpaperAudio {
    fn default() -> Self {
        Self {
            volume: 0,
            mute: false,
            sink: None,
            analysis: wlr_control::protocol::WallpaperAudio::DEFAULT_ANALYSIS,
            source: None,
        }
    }
}

impl WallpaperAudio {
    /// The monitor the analysis reads, or `None` when analysis is off.
    pub fn analysis_source(&self) -> Option<&str> {
        self.analysis.then(|| {
            self.source
                .as_deref()
                .unwrap_or(crate::audio::DEFAULT_MONITOR)
        })
    }

    /// Parses the `audio` object of a wallpaper record; absent keys are defaults.
    pub fn parse(value: &Value) -> Result<Self> {
        let audio = object(value, &["volume", "mute", "sink", "analysis", "source"])?;
        let volume = match audio.get("volume") {
            None => 0,
            Some(value) => value.as_u64().context("audio volume must be an integer")?,
        };
        ensure!(volume <= 100, "audio volume must be in 0..100");
        let mute = match audio.get("mute") {
            None => false,
            Some(value) => value.as_bool().context("audio mute must be a boolean")?,
        };
        let analysis = audio
            .get("analysis")
            .map(|value| value.as_bool().context("audio analysis must be a boolean"))
            .transpose()?
            .unwrap_or(wlr_control::protocol::WallpaperAudio::DEFAULT_ANALYSIS);
        Ok(Self {
            volume: u8::try_from(volume).expect("the volume was checked to be at most 100"),
            mute,
            sink: optional_text(audio, "sink", 255)?,
            analysis,
            source: optional_text(audio, "source", 255)?,
        })
    }

    /// The canonical `audio` object: only the values that differ from the defaults.
    pub fn value(&self) -> Value {
        serde_json::to_value(self.wire()).expect("wallpaper audio always serializes")
    }

    /// The wire form in canonical shape (`{}` for the defaults).
    pub fn wire(&self) -> wlr_control::protocol::WallpaperAudio {
        wlr_control::protocol::WallpaperAudio {
            volume: Some(self.volume),
            mute: Some(self.mute),
            sink: self.sink.clone(),
            analysis: Some(self.analysis),
            source: self.source.clone(),
        }
        .canonical()
    }

    /// A wire record checked like a saved one.
    pub fn from_wire(audio: &wlr_control::protocol::WallpaperAudio) -> Result<Self> {
        Self::parse(&serde_json::to_value(audio)?)
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the wallpaper plays sound at all with these settings.
    pub fn audible(&self) -> bool {
        self.volume != 0
    }

    /// Whether a process playing `self` can play `next` without rebuilding
    /// its sound: the same sink and analysis, and volume staying on the same
    /// side of 0. Only the volume and mute may differ, and they change live
    /// (decision `audio/sound-belongs-to-wallpaper`).
    pub fn same_route(&self, next: &Self) -> bool {
        self.audible() == next.audible()
            && self.sink == next.sink
            && self.analysis == next.analysis
            && self.source == next.source
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WallpaperRecord {
    audio: WallpaperAudio,
    used: u64,
}

impl WallpaperRecord {
    fn value(&self) -> Value {
        json!({"audio":self.audio.value()})
    }
}

/// Saved wallpaper records keyed by the canonical base project directory
/// ([`wallpaper_key`]). A wallpaper without a record plays with the default
/// sound; a record with only defaults is never kept. Records also keep the
/// order of their last use, saved next to the desired document.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wallpapers {
    records: BTreeMap<PathBuf, WallpaperRecord>,
    clock: u64,
}

/// Equal when they hold the same records in the same order of use.
impl PartialEq for Wallpapers {
    fn eq(&self, other: &Self) -> bool {
        self.records.len() == other.records.len()
            && self.by_recency().into_iter().zip(other.by_recency()).all(
                |((key, record), (other_key, other_record))| {
                    key == other_key && record.audio == other_record.audio
                },
            )
    }
}

impl Eq for Wallpapers {}

impl Wallpapers {
    /// The field of a saved document (the boot Store, `intent.json`) that
    /// orders its records, oldest use first; absent when there are none.
    pub const RECENCY_FIELD: &str = "wallpaper_recency";

    /// The `wallpapers` section of a desired document; absent is empty.
    /// Records with only defaults are dropped.
    pub fn from_document(document: &Value) -> Result<Self> {
        let mut wallpapers = Self::default();
        for (key, audio) in Self::parse_records(document, None)? {
            wallpapers.set(key, audio);
        }
        Ok(wallpapers)
    }

    /// Reads the records of a saved document (`desired.wallpapers` and
    /// [`Self::RECENCY_FIELD`]) in their saved order of use.
    pub fn from_saved(saved: &Value) -> Result<Self> {
        const MISMATCH: &str = "saved wallpaper recency does not match the records";

        let recency = saved.get(Self::RECENCY_FIELD);
        let mut remaining = Self::parse_records(&saved["desired"], None)?;
        let mut wallpapers = Self::default();
        if remaining.is_empty() && recency.is_none() {
            return Ok(wallpapers);
        }
        let keys = recency.and_then(Value::as_array).context(MISMATCH)?;
        ensure!(!keys.is_empty() && keys.len() == remaining.len(), MISMATCH);
        for key in keys {
            let key = key.as_str().context(MISMATCH)?;
            let (path, audio) = remaining.remove_entry(Path::new(key)).context(MISMATCH)?;
            ensure!(path.as_os_str() == key && !audio.is_default(), MISMATCH);
            wallpapers.set(path, audio);
        }
        Ok(wallpapers)
    }

    /// The records a request carries, defaults kept: a default record
    /// replaces the saved one with the default sound.
    pub fn edits_from_document(document: &Value) -> Result<BTreeMap<PathBuf, WallpaperAudio>> {
        Self::parse_records(document, Some(MAX_OUTPUTS))
    }

    fn parse_records(
        document: &Value,
        limit: Option<usize>,
    ) -> Result<BTreeMap<PathBuf, WallpaperAudio>> {
        let Some(section) = document.get("wallpapers") else {
            return Ok(BTreeMap::new());
        };
        let records = section
            .as_object()
            .context("wallpapers must be an object keyed by project directory")?;
        if let Some(limit) = limit {
            ensure!(
                records.len() <= limit,
                "wallpapers must not have more than {limit} entries"
            );
        }
        let mut parsed = BTreeMap::new();
        for (key, record) in records {
            ensure!(
                !key.is_empty()
                    && key.len() <= 4096
                    && !key.chars().any(char::is_control)
                    && Path::new(key).is_absolute(),
                "wallpaper key must be an absolute path of at most 4096 bytes without control characters"
            );
            let fields =
                object(record, &["audio"]).with_context(|| format!("wallpaper record {key:?}"))?;
            let sound = match fields.get("audio") {
                None => WallpaperAudio::default(),
                Some(value) => WallpaperAudio::parse(value)
                    .with_context(|| format!("wallpaper record {key:?}"))?,
            };
            parsed.insert(PathBuf::from(key), sound);
        }
        Ok(parsed)
    }

    /// Writes the records and their order of use into a saved document, the
    /// counterpart of [`Self::from_saved`]; neither field when empty.
    pub fn save_into(&self, saved: &mut Value) -> Result<()> {
        self.store_into(&mut saved["desired"])?;
        let fields = saved
            .as_object_mut()
            .context("saved document is not an object")?;
        if self.records.is_empty() {
            fields.remove(Self::RECENCY_FIELD);
            return Ok(());
        }
        let keys = self
            .by_recency()
            .into_iter()
            .map(|(key, _)| path_text(key).map(|key| json!(key)))
            .collect::<Result<Vec<_>>>()?;
        fields.insert(Self::RECENCY_FIELD.to_owned(), Value::Array(keys));
        Ok(())
    }

    /// Moves the records out of a saved document, leaving neither field.
    pub fn take_saved(saved: &mut Value) -> Result<Self> {
        let wallpapers = Self::from_saved(saved)?;
        Self::default().save_into(saved)?;
        Ok(wallpapers)
    }

    /// Writes the section into a desired document; no section when empty.
    pub fn store_into(&self, document: &mut Value) -> Result<()> {
        let fields = document
            .as_object_mut()
            .context("desired document is not an object")?;
        if self.records.is_empty() {
            fields.remove("wallpapers");
            return Ok(());
        }
        let mut records = Map::new();
        for (key, record) in &self.records {
            records.insert(path_text(key)?.to_owned(), record.value());
        }
        fields.insert("wallpapers".to_owned(), Value::Object(records));
        Ok(())
    }

    /// The saved sound of `key`, or the default sound.
    pub fn audio(&self, key: &Path) -> WallpaperAudio {
        self.records
            .get(key)
            .map(|record| record.audio.clone())
            .unwrap_or_default()
    }

    /// Replaces the record of `key`; the default sound removes it.
    pub fn set(&mut self, key: PathBuf, sound: WallpaperAudio) {
        if sound.is_default() {
            self.records.remove(&key);
        } else {
            self.records.insert(
                key,
                WallpaperRecord {
                    audio: sound,
                    used: self.clock,
                },
            );
            self.clock += 1;
        }
    }

    pub fn contains(&self, key: &Path) -> bool {
        self.records.contains_key(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &Path> {
        self.records.keys().map(PathBuf::as_path)
    }

    /// Marks all matching records as used, in key order.
    pub fn touch_matching(&mut self, mut matches: impl FnMut(&Path) -> bool) {
        for (key, record) in &mut self.records {
            if matches(key) {
                record.used = self.clock;
                self.clock += 1;
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Path) -> bool) {
        self.records.retain(|key, _| keep(key));
    }

    /// Memory follows a written boot Store: the records it evicted are gone.
    pub fn forget(&mut self, evicted: &BTreeSet<PathBuf>) {
        self.retain(|key| !evicted.contains(key));
    }

    fn by_recency(&self) -> Vec<(&Path, &WallpaperRecord)> {
        let mut entries: Vec<_> = self
            .records
            .iter()
            .map(|(key, record)| (key.as_path(), record))
            .collect();
        entries.sort_unstable_by_key(|(_, record)| record.used);
        entries
    }

    /// The keys in their order of use, oldest first.
    pub fn oldest_first(&self) -> impl Iterator<Item = &Path> {
        self.by_recency().into_iter().map(|(key, _)| key)
    }

    pub fn remove(&mut self, key: &Path) {
        self.records.remove(key);
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// The key of an assignment's wallpaper (decision
/// `audio/sound-belongs-to-wallpaper`): the canonical base project directory.
/// A workshop preset resolves to its base, so a preset and its base share one
/// record and one playback lease. Needs the project on disk.
pub(crate) fn wallpaper_key(assignment: &Assignment) -> Result<PathBuf> {
    let resolved = crate::project_selection::resolve_with_preset(
        &assignment.project,
        assignment.preset.as_deref(),
        &assignment.dependencies,
    )?;
    Ok(resolved.base_root().to_owned())
}

/// Explicit browser rendering backend; the wgpu presentation backend is unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum WebRendererPolicy {
    Software,
    #[default]
    Hardware,
}

impl WebRendererPolicy {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "software" => Ok(Self::Software),
            "hardware" => Ok(Self::Hardware),
            _ => bail!("web renderer must be software or hardware"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Hardware => "hardware",
        }
    }
}

/// Browser options of a Web assignment; the trusted helper and runtime are
/// the installation's (decision `packaging/worker-paths-install-property`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WebSettings {
    pub timezone: Option<String>,
    pub renderer_policy: WebRendererPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Assignment {
    pub output: String,
    pub project: PathBuf,
    pub dependencies: BTreeMap<String, PathBuf>,
    pub assets: Option<PathBuf>,
    /// Configured cap in `FPS_RANGE`. With `refresh-divisor` (where the key is
    /// refused) the producer cap derived from the divisor.
    pub fps: u32,
    /// How the frame rate maps onto the output refresh; `cap` when the key is
    /// absent. `refresh-divisor` carries its divisor.
    pub fps_mode: wlr_platform::FpsMode,
    pub presentation_mode: crate::presentation::Mode,
    pub web: Option<WebSettings>,
    /// Whether this wallpaper may receive pointer input.
    pub pointer: bool,
    /// Video color conversion; the key is written only for the non-default `cpu`.
    pub video_color: crate::video::VideoColor,
    /// Explicitly selected preset project applied over `project`.
    pub preset: Option<PathBuf>,
    /// User property values over default and preset. Checked
    /// against the wallpaper's schema when the project is resolved.
    pub properties: BTreeMap<String, wlr_content::PropertyValue>,
    /// Occluded/fullscreen policies; defaults when the key is absent.
    pub power: power::OutputPower,
    /// How the picture fills the output; `cover` is not written.
    pub fit: wlr_control::protocol::Fit,
    /// Visible part of a `cover` picture; only with `cover`, the
    /// centre is not written.
    pub position: wlr_control::protocol::Position,
    /// Speed of the media clock. Both an absent rate and `1` mean normal speed.
    pub playback_rate: Option<wlr_control::protocol::PlaybackRate>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Config {
    pub assignments: Vec<Assignment>,
}

/// An independent configuration or the manager’s grouped topology plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeConfig {
    Independent(Config),
    Shared(SharedConfig),
}
impl RuntimeConfig {
    /// Reads the `config` of a worker bootstrap the manager wrote itself: a
    /// group root gets its topology plan's Shared document
    /// (`SharedConfig::encode`, current version with `groups`), an
    /// independent worker its one assignment. Unlike [`Self::parse`] the
    /// groups are kept: they are the plan, not saved intent. Never for a
    /// saved file or a client request.
    pub(crate) fn parse_plan(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "config exceeds 1 MiB");
        let value: Value = serde_json::from_slice(bytes)?;
        if value.get("groups").is_some() {
            Ok(Self::Shared(Config::parse_shared_v2(bytes)?))
        } else {
            Self::parse(bytes)
        }
    }

    /// Reads a desired document with independent assignments at the current version.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        Ok(Self::Independent(Config::parse(bytes)?))
    }
    pub(crate) fn parse_saved(bytes: &[u8]) -> Result<Self> {
        Ok(Self::Independent(Config::parse_saved(bytes)?))
    }
    pub(crate) fn assignments(&self) -> &[Assignment] {
        match self {
            Self::Independent(config) => &config.assignments,
            Self::Shared(config) => config.assignments(),
        }
    }
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        match self {
            Self::Independent(config) => config.encode(),
            Self::Shared(config) => config.encode(),
        }
    }
}

/// The version used for every desired document and topology plan.
pub(crate) const fn document_version() -> u64 {
    CURRENT_VERSION
}

/// Validates and re-encodes a current desired document, retaining an explicit `manager` section.
pub(crate) fn canonical_desired(value: &Value) -> Result<Value> {
    let bytes = serde_json::to_vec(value)?;
    let config = RuntimeConfig::parse_saved(&bytes)?;
    let mut encoded: Value = serde_json::from_slice(&config.encode()?)?;
    // An explicit section, even all defaults, is a reset; absent is "unchanged".
    if let Some(manager) = power::ManagerPower::from_document(value)? {
        encoded["manager"] = manager.value();
    }
    Wallpapers::from_document(value)?.store_into(&mut encoded)?;
    Ok(encoded)
}

impl Config {
    /// Parses a desired document in the current schema.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::parse_with_wallpaper_limit(bytes, Some(MAX_OUTPUTS))
    }

    /// Saved documents can include remembered sounds, within the file size limit.
    pub(crate) fn parse_saved(bytes: &[u8]) -> Result<Self> {
        Self::parse_with_wallpaper_limit(bytes, None)
    }

    fn parse_with_wallpaper_limit(bytes: &[u8], limit: Option<usize>) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "config exceeds 1 MiB");
        let value: Value = serde_json::from_slice(bytes).context("parsing manager config")?;
        require_config_version(&value)?;
        let object = object(&value, &["version", "assignments", "wallpapers", "manager"])?;
        power::ManagerPower::from_document(&value)?;
        Wallpapers::parse_records(&value, limit)?;
        let assignments = object
            .get("assignments")
            .and_then(Value::as_array)
            .context("config assignments must be an array")?;
        let result = parse_assignments(assignments)?;
        Ok(Self {
            assignments: result,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let assignments = self
            .assignments
            .iter()
            .map(Assignment::value)
            .collect::<Result<Vec<_>>>()?;
        let version = document_version();
        let value = json!({"version":version,"assignments":assignments});
        let mut bytes = serde_json::to_vec_pretty(&value)?;
        bytes.push(b'\n');
        // Callers may construct structs directly; serialization must validate too.
        Self::parse(&bytes)?;
        Ok(bytes)
    }
}

fn integer_version(value: &Value, key: &str) -> Option<i128> {
    let value = value.get(key)?;
    value
        .as_u64()
        .map(i128::from)
        .or_else(|| value.as_i64().map(i128::from))
}

/// Checks the desired document version before interpreting its contents.
pub(crate) fn require_config_version(value: &Value) -> Result<()> {
    let version = integer_version(value, "version").with_context(|| {
        format!("config version must be an integer; this release reads {CURRENT_VERSION}")
    })?;
    ensure!(
        version == i128::from(CURRENT_VERSION),
        "unsupported config version {version}; this release reads {CURRENT_VERSION}"
    );
    Ok(())
}

fn parse_assignments(assignments: &[Value]) -> Result<Vec<Assignment>> {
    ensure!(
        assignments.len() <= MAX_OUTPUTS,
        "config exceeds {MAX_OUTPUTS} outputs"
    );
    let mut outputs = BTreeSet::new();
    let mut result = Vec::with_capacity(assignments.len());
    for (index, value) in assignments.iter().enumerate() {
        // Name the offending entry: a settings UI maps the error back to one output.
        let assignment = Assignment::parse(value).with_context(|| {
            match value.get("output").and_then(Value::as_str) {
                Some(output) if output.len() <= 255 && !output.chars().any(char::is_control) => {
                    format!("assignment {index} (output {output:?})")
                }
                _ => format!("assignment {index}"),
            }
        })?;
        ensure!(
            outputs.insert(assignment.output.clone()),
            "duplicate output assignment"
        );
        result.push(assignment);
    }
    Ok(result)
}

// The planner is also exercised directly by filesystem-only configuration tests.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "some Shared planning helpers are used only in tests"
    )
)]
#[path = "config_shared.rs"]
pub(crate) mod shared;

#[path = "config_power.rs"]
pub(crate) mod power;

impl Assignment {
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        Self::from_wire(&wire::parse_assignment(value.clone())?)
    }

    /// Validates a decoded assignment and applies the manager's defaults.
    pub(crate) fn from_wire(assignment: &wire::Assignment) -> Result<Self> {
        if !wire::valid_output_name(&assignment.output) {
            checked_text("output", &assignment.output, MAX_OUTPUT_NAME_BYTES)?;
            bail!("output must use ASCII letters, digits, hyphens, dots, colons or underscores");
        }
        let project = checked_path("project", &assignment.project)?;
        let mut dependencies = BTreeMap::new();
        for dependency in &assignment.dependencies {
            crate::project_selection::insert(
                &mut dependencies,
                &dependency.id,
                dependency
                    .root
                    .to_str()
                    .context("dependency root is not UTF-8")?,
            )?;
        }
        let assets = assignment
            .assets
            .as_deref()
            .map(|path| checked_path("assets", path))
            .transpose()?;
        let preset = assignment
            .preset
            .as_deref()
            .map(|path| checked_path("preset", path))
            .transpose()?;
        let fps_mode = wlr_platform::FpsMode::parse(
            assignment.fps_mode.code(),
            assignment.divisor.map(u64::from),
        )
        .map_err(anyhow::Error::msg)?;
        let fps = match fps_mode {
            wlr_platform::FpsMode::Cap => {
                let fps = assignment.fps.unwrap_or(wire::Assignment::DEFAULT_FPS);
                ensure!(
                    FPS_RANGE.contains(&fps),
                    "fps must be in {}..{}",
                    FPS_RANGE.start(),
                    FPS_RANGE.end()
                );
                fps
            }
            wlr_platform::FpsMode::RefreshDivisor(divisor) => {
                ensure!(
                    assignment.fps.is_none(),
                    "fps is not valid with fps_mode \"refresh-divisor\"; the divisor sets the rate"
                );
                divisor.producer_fps()
            }
        };
        let presentation_mode = match assignment.presentation_mode {
            None | Some(wire::PresentationMode::Source) => crate::presentation::Mode::Source,
            Some(wire::PresentationMode::Fixed) => crate::presentation::Mode::Fixed,
        };
        let web = if let Some(web) = &assignment.web {
            if let Some(timezone) = &web.timezone {
                checked_text("timezone", timezone, 255)?;
            }
            Some(WebSettings {
                timezone: web.timezone.clone(),
                renderer_policy: match web.renderer_policy {
                    None | Some(wire::WebRendererPolicy::Hardware) => WebRendererPolicy::Hardware,
                    Some(wire::WebRendererPolicy::Software) => WebRendererPolicy::Software,
                },
            })
        } else {
            None
        };
        let video_color = match assignment.video_color {
            wire::VideoColor::Gpu => crate::video::VideoColor::Gpu,
            wire::VideoColor::Cpu => crate::video::VideoColor::Cpu,
        };
        let power = power::OutputPower::from_wire(assignment.power.as_ref())?;
        ensure!(
            assignment.fit.accepts_position(assignment.position),
            "position is valid only with fit \"cover\", not with \"{}\"",
            assignment.fit
        );
        ensure!(
            assignment.properties.len() <= MAX_USER_PROPERTIES,
            "properties exceed {MAX_USER_PROPERTIES} entries"
        );
        let mut properties = BTreeMap::new();
        for (name, value) in &assignment.properties {
            checked_text("property name", name, 1024)?;
            properties.insert(name.clone(), property_from_wire(value.clone()));
        }
        Ok(Self {
            output: assignment.output.clone(),
            project,
            dependencies,
            assets,
            fps,
            fps_mode,
            presentation_mode,
            web,
            pointer: assignment.pointer_or_default(),
            video_color,
            preset,
            properties,
            power,
            fit: assignment.fit.clone(),
            position: assignment.position,
            playback_rate: assignment.playback_rate.filter(|rate| !rate.is_normal()),
        })
    }

    /// The form used by both status and the saved document.
    pub(crate) fn to_wire(&self) -> wire::Assignment {
        let (fps_mode, fps, divisor) = match self.fps_mode {
            wlr_platform::FpsMode::Cap => (wire::FpsMode::Cap, Some(self.fps), None),
            wlr_platform::FpsMode::RefreshDivisor(divisor) => (
                wire::FpsMode::RefreshDivisor,
                None,
                Some(u8::try_from(divisor.get()).expect("refresh divisors are at most 8")),
            ),
        };
        wire::Assignment {
            output: self.output.clone(),
            project: self.project.clone(),
            dependencies: self
                .dependencies
                .iter()
                .map(|(id, root)| wire::Dependency {
                    id: id.clone(),
                    root: root.clone(),
                })
                .collect(),
            assets: self.assets.clone(),
            fps,
            fps_mode,
            divisor,
            presentation_mode: match self.presentation_mode {
                crate::presentation::Mode::Source => None,
                crate::presentation::Mode::Fixed => Some(wire::PresentationMode::Fixed),
            },
            web: self.web.as_ref().map(|web| wire::WebSettings {
                timezone: web.timezone.clone(),
                renderer_policy: Some(match web.renderer_policy {
                    WebRendererPolicy::Hardware => wire::WebRendererPolicy::Hardware,
                    WebRendererPolicy::Software => wire::WebRendererPolicy::Software,
                }),
            }),
            pointer: (!self.pointer).then_some(false),
            video_color: match self.video_color {
                crate::video::VideoColor::Gpu => wire::VideoColor::Gpu,
                crate::video::VideoColor::Cpu => wire::VideoColor::Cpu,
            },
            preset: self.preset.clone(),
            properties: self
                .properties
                .iter()
                .map(|(name, value)| (name.clone(), property_to_wire(value)))
                .collect(),
            power: self.power.to_wire(),
            fit: self.fit.clone(),
            position: self.position,
            playback_rate: self.playback_rate.filter(|rate| !rate.is_normal()),
        }
    }

    /// The playback rate, normal speed when none is stored.
    pub fn rate(&self) -> wire::PlaybackRate {
        self.playback_rate.unwrap_or_default()
    }

    pub fn value(&self) -> Result<Value> {
        Ok(serde_json::to_value(self.to_wire())?)
    }
}

pub(crate) fn property_from_wire(value: wire::PropertyValue) -> wlr_content::PropertyValue {
    use wlr_content::{ComboValue, PropertyValue};

    match value {
        wire::PropertyValue::Bool(value) => PropertyValue::Bool(value),
        wire::PropertyValue::Number(value) => PropertyValue::Number(value),
        wire::PropertyValue::Color(value) => PropertyValue::Color(value),
        wire::PropertyValue::Text(value) => PropertyValue::Text(value),
        wire::PropertyValue::Combo(value) => PropertyValue::Combo(match value {
            wire::ComboValue::Number(value) => ComboValue::Number(value),
            wire::ComboValue::Text(value) => ComboValue::Text(value),
        }),
        wire::PropertyValue::File(value) => PropertyValue::File(value),
        wire::PropertyValue::Directory(value) => PropertyValue::Directory(value),
        wire::PropertyValue::SceneTexture(value) => PropertyValue::SceneTexture(value),
    }
}

pub(crate) fn property_to_wire(value: &wlr_content::PropertyValue) -> wire::PropertyValue {
    use wlr_content::{ComboValue, PropertyValue};

    match value {
        PropertyValue::Bool(value) => wire::PropertyValue::Bool(*value),
        PropertyValue::Number(value) => wire::PropertyValue::Number(*value),
        PropertyValue::Color(value) => wire::PropertyValue::Color(*value),
        PropertyValue::Text(value) => wire::PropertyValue::Text(value.clone()),
        PropertyValue::Combo(value) => wire::PropertyValue::Combo(match value {
            ComboValue::Number(value) => wire::ComboValue::Number(*value),
            ComboValue::Text(value) => wire::ComboValue::Text(value.clone()),
        }),
        PropertyValue::File(value) => wire::PropertyValue::File(value.clone()),
        PropertyValue::Directory(value) => wire::PropertyValue::Directory(value.clone()),
        PropertyValue::SceneTexture(value) => wire::PropertyValue::SceneTexture(value.clone()),
    }
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str().context("manager config paths must be UTF-8")
}

fn object<'a>(value: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>> {
    let object = value.as_object().context("expected a config object")?;
    for key in object.keys() {
        ensure!(
            allowed.contains(&key.as_str()),
            "unknown config field {key:?}"
        );
    }
    Ok(object)
}

fn text(fields: &Map<String, Value>, key: &str, limit: usize) -> Result<String> {
    let value = fields
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("{key} must be a string"))?;
    checked_text(key, value, limit)?;
    Ok(value.to_owned())
}

fn checked_text(key: &str, value: &str, limit: usize) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control),
        "{key} must contain 1..{limit} bytes without control characters"
    );
    Ok(())
}

fn optional_text(fields: &Map<String, Value>, key: &str, limit: usize) -> Result<Option<String>> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(fields, key, limit).map(Some),
    }
}

fn checked_path(key: &str, path: &Path) -> Result<PathBuf> {
    let value = path
        .to_str()
        .with_context(|| format!("{key} must be a UTF-8 path"))?;
    checked_text(key, value, 4096)?;
    ensure!(path.is_absolute(), "{key} must be an absolute path");
    Ok(path.to_owned())
}

/// The validated boot Store fields needed to restore the in-memory manager.
#[derive(Debug, Default)]
pub(crate) struct BootState {
    pub(crate) confirmed: Config,
    pub(crate) desired: Config,
    /// The desired document's wallpaper records.
    pub(crate) wallpapers: Wallpapers,
    pub(crate) enabled: BTreeSet<String>,
    pub(crate) revision: u64,
    pub(crate) runtime_active: bool,
    pub(crate) failures: BTreeMap<String, wlr_control::protocol::Problem>,
    pub(crate) manager_power: power::ManagerPower,
}

/// Validates the Store and retains the original document for recovery.
pub(crate) fn recovery_state(bytes: &[u8]) -> Result<Value> {
    parse_boot_state(bytes).map(|(document, _)| document)
}

/// Decodes and validates a current-version boot Store for restore or recovery.
pub(crate) fn parse_boot_state(bytes: &[u8]) -> Result<(Value, BootState)> {
    ensure!(bytes.len() <= MAX_BYTES, "manager state exceeds 1 MiB");
    let value: Value = serde_json::from_slice(bytes).context("parsing saved manager state")?;
    const REQUIRED: [&str; 8] = [
        "version",
        "revision",
        "confirmed",
        "previous_confirmed",
        "desired",
        "enabled",
        "runtime_active",
        "failures",
    ];
    const OPTIONAL: [&str; 1] = [Wallpapers::RECENCY_FIELD];
    let allowed: Vec<&str> = REQUIRED.into_iter().chain(OPTIONAL).collect();
    let fields = object(&value, &allowed)?;
    ensure!(
        value["version"].as_u64() == Some(STORE_VERSION),
        "unsupported manager state version {}; this release reads {STORE_VERSION}",
        value["version"]
    );
    for key in REQUIRED {
        ensure!(
            fields.contains_key(key),
            "manager state is missing field {key}"
        );
    }
    let revision = value["revision"]
        .as_u64()
        .context("state revision must be u64")?;
    let runtime_active = value["runtime_active"]
        .as_bool()
        .context("runtime marker must be boolean")?;
    let confirmed = Config::parse(&serde_json::to_vec(&value["confirmed"])?)?;
    let previous_confirmed = Config::parse(&serde_json::to_vec(&value["previous_confirmed"])?)?;
    let desired = Config::parse_saved(&serde_json::to_vec(&value["desired"])?)?;
    let manager_power = power::ManagerPower::from_document(&value["desired"])?.unwrap_or_default();
    let wallpapers = Wallpapers::from_saved(&value)?;
    let names: BTreeSet<_> = [&confirmed, &previous_confirmed, &desired]
        .into_iter()
        .flat_map(|config| &config.assignments)
        .map(|assignment| assignment.output.as_str())
        .collect();
    ensure!(
        names.len() <= MAX_OUTPUTS,
        "saved state exceeds {MAX_OUTPUTS} outputs"
    );
    let enabled_names = value["enabled"]
        .as_array()
        .context("enabled outputs must be an array")?;
    let mut enabled = BTreeSet::new();
    for name in enabled_names {
        let name = name.as_str().context("enabled output must be a string")?;
        ensure!(
            desired
                .assignments
                .iter()
                .any(|assignment| assignment.output == name)
                && enabled.insert(name.to_owned()),
            "unknown or duplicate enabled output"
        );
    }
    let failures = value["failures"]
        .as_object()
        .context("failures must be an object")?;
    ensure!(failures.len() <= MAX_OUTPUTS, "too many saved failures");
    let mut saved_failures = BTreeMap::new();
    for (name, reason) in failures {
        ensure!(
            !name.is_empty()
                && name.len() <= MAX_OUTPUT_NAME_BYTES
                && !name.chars().any(char::is_control),
            "invalid failure output"
        );
        saved_failures.insert(name.clone(), saved_failure(reason)?);
    }
    Ok((
        value,
        BootState {
            confirmed,
            desired,
            wallpapers,
            enabled,
            revision,
            runtime_active,
            failures: saved_failures,
            manager_power,
        },
    ))
}

/// A pinned private directory plus an exclusive, kernel-released writer lock.
pub(crate) struct Store {
    directory: File,
    _lock: File,
    #[cfg(test)]
    fail_next_directory_sync: std::cell::Cell<bool>,
}

#[derive(Debug)]
pub(crate) enum Durability {
    Durable,
    /// The new state is visible, but a crash may lose the directory update.
    VisibleNotSynced(String),
}

/// A written boot Store document ([`Store::write_manager`]).
#[derive(Debug)]
pub(crate) struct ManagerWrite {
    pub(crate) durability: Durability,
    /// Wallpaper records given up to fit the document within [`MAX_BYTES`];
    /// whoever holds the records in memory forgets them ([`Wallpapers::forget`]).
    pub(crate) evicted: BTreeSet<PathBuf>,
}

/// Distinguishes a missing document from one set aside during loading.
#[derive(Debug)]
pub(crate) enum VersionedState {
    Missing,
    SetAside,
    Current(Value),
}

/// Context for a failed rename or directory sync while setting aside a state file.
#[derive(Debug)]
pub(crate) struct SetAsideError(String);

impl std::fmt::Display for SetAsideError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug)]
struct EntryTooLarge;

impl std::fmt::Display for EntryTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("manager metadata exceeds byte limit")
    }
}

impl std::error::Error for EntryTooLarge {}

/// How [`Store::open_with`] treats a writer lock that is currently held.
#[derive(Clone, Copy)]
enum LockWait {
    /// Production: a held lock means another owner; refuse immediately.
    Refuse,
    /// Tests only: wait for a released owner's last descriptor to close.
    #[cfg(test)]
    Block,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, LockWait::Refuse)
    }

    /// Reopens a store whose previous owner this process has already dropped.
    ///
    /// The writer lock is an flock on an open file description. A child that a
    /// sibling test thread spawns at the wrong moment inherits the descriptor and
    /// keeps the lock until its `exec` closes the CLOEXEC copy, so an immediate
    /// reopen can observe "already owned" without a real second owner. Waiting on
    /// the lock ends exactly when that copy closes; the bound turns a genuine
    /// leaked owner into a test failure instead of a hang.
    #[cfg(test)]
    pub fn reopen(path: &Path) -> Result<Self> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = path.to_owned();
        std::thread::spawn(move || {
            // The receiver may have timed out; a late result is dropped with it.
            let _ = sender.send(Self::open_with(&path, LockWait::Block));
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(60))
            .context("manager store lock was not released within 60 s")?
    }

    fn open_with(path: &Path, wait: LockWait) -> Result<Self> {
        ensure!(path.is_absolute(), "manager store must be an absolute path");
        let parent_path = path
            .parent()
            .context("manager store requires a parent directory")?;
        let name = path
            .file_name()
            .context("manager store requires a directory name")?;
        let parent = File::from(rustix::fs::open(
            parent_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        match rustix::fs::mkdirat(&parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error).context("creating manager store"),
        }
        let directory = File::from(rustix::fs::openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        check_private(&directory, true)?;
        // Persist the directory entry itself, including retry after a previous
        // open created it but failed before the parent became durable.
        parent
            .sync_all()
            .context("synchronizing manager store parent")?;
        let lock = File::from(rustix::fs::openat(
            &directory,
            "writer.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        check_private(&lock, false)?;
        check_lock_identity(&directory, &lock)?;
        match wait {
            LockWait::Refuse => lock.try_lock().context("manager store is already owned")?,
            #[cfg(test)]
            LockWait::Block => lock.lock().context("waiting for the manager store lock")?,
        }
        check_lock_identity(&directory, &lock)?;
        Ok(Self {
            directory,
            _lock: lock,
            #[cfg(test)]
            fail_next_directory_sync: std::cell::Cell::new(false),
        })
    }

    /// Sets aside a foreign or oversized boot Store before intent seeding and epoch recovery.
    pub(crate) fn prepare_boot_store(&self) -> Result<()> {
        self.read_current_state(BOOT_STORE_FILE, MAX_BYTES, "version", STORE_VERSION)
            .map(drop)
    }

    /// Loads a current state document, or returns `None` if it is missing or set aside.
    pub(crate) fn read_current_state(
        &self,
        name: &str,
        limit: usize,
        version_key: &str,
        current: u64,
    ) -> Result<Option<Value>> {
        match self.read_versioned_state(name, limit, version_key, current)? {
            VersionedState::Current(value) => Ok(Some(value)),
            VersionedState::Missing | VersionedState::SetAside => Ok(None),
        }
    }

    /// Loads a versioned entry, setting aside oversized or non-current documents.
    pub(crate) fn read_versioned_state(
        &self,
        name: &str,
        limit: usize,
        version_key: &str,
        current: u64,
    ) -> Result<VersionedState> {
        let bytes = match self.read_entry(name, limit) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(VersionedState::Missing),
            Err(error) if error.is::<EntryTooLarge>() => {
                let backup = self.set_aside(name, "unknown")?;
                eprintln!(
                    "manager: {name} exceeds {limit} bytes: set aside as {backup}, starting with defaults"
                );
                return Ok(VersionedState::SetAside);
            }
            Err(error) => return Err(error),
        };
        Ok(self
            .current_state(&bytes, name, version_key, current)?
            .map_or(VersionedState::SetAside, VersionedState::Current))
    }

    /// Parses a state envelope if its version is current. A foreign or unreadable
    /// version is set aside under the writer lock (decision `architecture/no-backward-compatibility`).
    fn current_state(
        &self,
        bytes: &[u8],
        name: &str,
        version_key: &str,
        current: u64,
    ) -> Result<Option<Value>> {
        let value = serde_json::from_slice(bytes).ok();
        let version = value
            .as_ref()
            .and_then(|value| integer_version(value, version_key));
        if version == Some(i128::from(current)) {
            return Ok(value);
        }
        let found = version.map_or_else(|| "unknown".to_owned(), |version| version.to_string());
        let backup = self.set_aside(name, &found)?;
        eprintln!(
            "manager: {name} has {version_key} {found}, this release reads {current}: set aside as {backup}, starting with defaults"
        );
        Ok(None)
    }

    /// Renames a manager-owned entry relative to the pinned directory and syncs it.
    fn set_aside(&self, name: &str, version: &str) -> Result<String> {
        let backup = format!("{name}.old-v{version}");
        rustix::fs::renameat(&self.directory, name, &self.directory, &backup)
            .with_context(|| SetAsideError(format!("setting aside {name} as {backup}")))?;
        self.sync_replacement().with_context(|| {
            SetAsideError(format!(
                "syncing directory after setting aside {name} as {backup}"
            ))
        })?;
        Ok(backup)
    }

    pub fn read(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(BOOT_STORE_FILE, MAX_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn read_desktop_policy(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(DESKTOP_POLICY_FILE, DESKTOP_POLICY_MAX_BYTES)
    }
    pub(crate) fn replace_desktop_policy(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(DESKTOP_POLICY_FILE, bytes, DESKTOP_POLICY_MAX_BYTES)
    }

    /// The boot-independent user intent (decision `manager/intent-stored-outside-boot-store`); only in a Store
    /// opened on the `--intent-dir` directory.
    #[cfg(test)]
    pub(crate) fn read_intent(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(INTENT_FILE, MAX_BYTES)
    }
    pub(crate) fn replace_intent(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(INTENT_FILE, bytes, MAX_BYTES)
    }

    /// The registry of seen monitors (decision `manager/output-registry`).
    #[cfg(test)]
    pub(crate) fn read_outputs(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(
            OUTPUTS_FILE,
            crate::manager_runtime::output_registry::MAX_FILE_BYTES,
        )
    }
    pub(crate) fn replace_outputs(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(
            OUTPUTS_FILE,
            bytes,
            crate::manager_runtime::output_registry::MAX_FILE_BYTES,
        )
    }

    /// The cache of post-prepare Shared refusals (decision `shared/auto-topology`,
    /// transition 7): a fact of this installation, kept apart from the Store
    /// document with its own version.
    #[cfg(test)]
    pub(crate) fn read_topology_refusals(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(TOPOLOGY_REFUSALS_FILE, MAX_BYTES)
    }
    pub(crate) fn replace_topology_refusals(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(TOPOLOGY_REFUSALS_FILE, bytes, MAX_BYTES)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn read_service_epoch(&self) -> Result<Option<Vec<u8>>> {
        self.read_entry(SERVICE_EPOCH_FILE, SERVICE_EPOCH_MAX_BYTES)
    }

    pub(crate) fn service_identity(&self) -> Result<(u64, u64, u64, u64)> {
        check_lock_identity(&self.directory, &self._lock)?;
        let directory = self.directory.metadata()?;
        let lock = self._lock.metadata()?;
        Ok((directory.dev(), directory.ino(), lock.dev(), lock.ino()))
    }

    fn read_entry(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let mut file = match rustix::fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).context("opening manager state"),
        };
        check_private_limit(&file, false, limit)?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(limit as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() == limit {
            // The file may have grown since its metadata was checked.
            match file.read_exact(&mut [0]) {
                Ok(()) => bail!(EntryTooLarge),
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {}
                Err(error) => return Err(error).context("checking manager state size"),
            }
        }
        Ok(Some(bytes))
    }

    #[cfg(test)]
    pub fn fail_next_directory_sync(&self) {
        self.fail_next_directory_sync.set(true);
    }

    fn sync_replacement(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_next_directory_sync.replace(false) {
            return Err(std::io::Error::other(
                "injected post-rename directory sync failure",
            ));
        }
        self.directory.sync_all()
    }

    /// Writes the boot Store document; the only way `manager.json` is
    /// written. Over [`MAX_BYTES`] the least recently used wallpaper records
    /// that `keep` does not name are evicted to fit the document (decision
    /// `audio/wallpaper-sound-remembered-after-unassign`). `before` sees the
    /// document exactly as it is written (a Shared service epoch reserves it).
    /// A failed pre-rename write leaves the previously committed bytes untouched.
    pub(crate) fn write_manager(
        &self,
        document: &mut Value,
        keep: impl Fn(&Path) -> bool,
        before: impl FnOnce(&Self, &Value) -> Result<()>,
    ) -> Result<ManagerWrite> {
        let fitted = crate::manager_runtime::wallpapers::fit_store_document(document, keep)?;
        before(self, document)?;
        let durability = self.replace_entry(BOOT_STORE_FILE, &fitted.bytes, MAX_BYTES)?;
        for key in &fitted.evicted {
            eprintln!(
                "manager: wallpaper sound record {} evicted: the saved state would exceed {MAX_BYTES} bytes",
                key.display(),
            );
        }
        Ok(ManagerWrite {
            durability,
            evicted: fitted.evicted,
        })
    }

    /// Test input: `manager.json` written as given, unfitted.
    #[cfg(test)]
    pub(crate) fn replace(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(BOOT_STORE_FILE, bytes, MAX_BYTES)
    }

    pub(crate) fn replace_service_epoch(&self, bytes: &[u8]) -> Result<Durability> {
        self.replace_entry(SERVICE_EPOCH_FILE, bytes, SERVICE_EPOCH_MAX_BYTES)
    }

    fn replace_entry(&self, target: &str, bytes: &[u8], limit: usize) -> Result<Durability> {
        ensure!(bytes.len() <= limit, "manager metadata exceeds byte limit");
        self.read_entry(target, limit)?; // Same nofollow/private/single-link policy.
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let name = format!(".manager-{}-{serial}.tmp", std::process::id());
        let mut created = false;
        let result = (|| -> Result<Durability> {
            let mut file = File::from(rustix::fs::openat(
                &self.directory,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?);
            created = true;
            file.write_all(bytes)?;
            file.sync_all()?;
            rustix::fs::renameat(&self.directory, &name, &self.directory, target)?;
            Ok(match self.sync_replacement() {
                Ok(()) => Durability::Durable,
                Err(error) => Durability::VisibleNotSynced(error.to_string()),
            })
        })();
        if result.is_err() && created {
            let _ = rustix::fs::unlinkat(&self.directory, &name, rustix::fs::AtFlags::empty());
        }
        result
    }
}

fn check_lock_identity(directory: &File, lock: &File) -> Result<()> {
    let path = rustix::fs::statat(
        directory,
        "writer.lock",
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )?;
    let fd = rustix::fs::fstat(lock)?;
    ensure!(
        path.st_dev == fd.st_dev && path.st_ino == fd.st_ino,
        "manager lock pathname changed inode"
    );
    Ok(())
}

fn check_private(file: &File, directory: bool) -> Result<()> {
    check_private_limit(file, directory, MAX_BYTES)
}

fn check_private_limit(file: &File, directory: bool, limit: usize) -> Result<()> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.uid() == rustix::process::geteuid().as_raw() && metadata.mode() & 0o077 == 0,
        "manager store entries must be private and user-owned"
    );
    if directory {
        ensure!(
            metadata.is_dir() && metadata.mode() & 0o777 == 0o700,
            "manager store must be a private 0700 directory"
        );
    } else {
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "manager store entry must be a regular file with one link"
        );
        ensure!(metadata.len() <= limit as u64, EntryTooLarge);
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/manager/config.rs"]
mod tests;

#[cfg(test)]
mod boot_store_tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    #[test]
    fn oversized_foreign_boot_store_is_set_aside() {
        struct TempDirectory(PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }

        let root = std::env::temp_dir().join(format!(
            "wlr-oversized-boot-store-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = TempDirectory(root);
        let directory = root.0.join("state");
        let store = Store::open(&directory).unwrap();
        let path = directory.join("manager.json");
        let mut bytes = serde_json::to_vec(&json!({"version": STORE_VERSION + 1})).unwrap();
        bytes.resize(MAX_BYTES + 1, b' ');
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(&bytes).unwrap();
        let original = file.metadata().unwrap();
        drop(file);

        assert!(store.read().is_err());
        let link = directory.join("hardlink");
        fs::hard_link(&path, &link).unwrap();
        assert!(store.prepare_boot_store().is_err());
        fs::remove_file(link).unwrap();

        store.prepare_boot_store().unwrap();

        let backup = fs::metadata(directory.join("manager.json.old-vunknown")).unwrap();
        assert_eq!(backup.ino(), original.ino());
        assert_eq!(backup.len(), (MAX_BYTES + 1) as u64);
        assert!(!path.exists());
        assert!(store.read().unwrap().is_none());
    }
}

#[cfg(test)]
#[path = "../tests/config/properties.rs"]
mod property_tests;

#[cfg(test)]
#[path = "../tests/config/placement.rs"]
mod placement_tests;
