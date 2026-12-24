//! The core of the protocol: what programs outside this repository are
//! promised in `docs/user/control-socket.md`, and nothing else (decision
//! `protocol/core-contract`).
//!
//! These types are the translation between that promise and the protocol of
//! this release. A connection over [`super::Contract::CORE`] reads
//! [`CoreClientFrame`] and is written [`CoreFrame`]; what has no form here does
//! not reach it. When the protocol changes, the conversions below change and
//! the types stay.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ErrorBody, ErrorCode, Event, Keys, OutputSet, OutputStatus, ProtocolRange, Reply, Request,
    ServerFrame, ServerHello, SettingsChange, Stage, Status, WallpaperChange,
};

/// Message of a `conflict` over the core.
const CHANGED_MEANWHILE: &str = "another program changed this meanwhile; try again";

/// `type` of every request of the core.
const REQUESTS: [&str; 4] = ["subscribe", "pause", "resume", "set-wallpaper-audio"];

/// A request over the core.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum CoreRequest {
    /// Follow the state.
    Subscribe {
        /// Also the pictures of the wallpapers on screen.
        #[serde(default)]
        pictures: bool,
    },
    /// Pause monitors; none named: all.
    Pause {
        /// The monitors.
        #[serde(default)]
        outputs: Option<OutputSet>,
    },
    /// Resume monitors; none named: all.
    Resume {
        /// The monitors.
        #[serde(default)]
        outputs: Option<OutputSet>,
    },
    /// Change the sound of a wallpaper.
    SetWallpaperAudio {
        /// Its key in the state.
        wallpaper: PathBuf,
        /// What to change; the rest stays.
        audio: CoreAudioChange,
    },
}

/// New values of sound settings; an absent one stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreAudioChange {
    /// Volume 0..=100.
    pub volume: Option<u8>,
    /// Mute flag.
    pub mute: Option<bool>,
}

impl CoreRequest {
    /// The request of this release's protocol that does it, given what the
    /// manager holds now.
    pub fn into_request(self, status: &Status) -> Request {
        match self {
            Self::Subscribe { pictures } => Request::Subscribe { pictures },
            Self::Pause { outputs } => Request::Pause { outputs },
            Self::Resume { outputs } => Request::Resume { outputs },
            Self::SetWallpaperAudio { wallpaper, audio } => {
                let known = status.wallpapers.iter();
                let name = known
                    .filter(|known| known.key == wallpaper)
                    .find_map(|known| known.name.clone())
                    .unwrap_or_else(|| wallpaper.to_string_lossy().into_owned());
                let mut set = Keys::new();
                set.extend(
                    audio
                        .volume
                        .map(|volume| ("volume".to_owned(), volume.into())),
                );
                set.extend(audio.mute.map(|mute| ("muted".to_owned(), mute.into())));
                Request::Change(SettingsChange {
                    wallpapers: vec![WallpaperChange {
                        wallpaper: name.into(),
                        set,
                        properties: Keys::new(),
                        outputs: None,
                    }],
                    ..SettingsChange::default()
                })
            }
        }
    }
}

/// A request frame over the core: `{"id":7,"request":{"type":…}}`.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreClientFrame {
    /// Id the answer carries.
    pub id: u64,
    /// The request.
    pub request: CoreRequest,
}

impl CoreClientFrame {
    /// Reads a frame.
    ///
    /// # Errors
    ///
    /// The refusal to answer with: `not-supported` for a request outside the
    /// core, `invalid-request` for anything malformed.
    pub fn parse(bytes: &[u8]) -> Result<Self, ErrorBody> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: u64,
            request: Value,
        }
        let invalid = |error: serde_json::Error| {
            ErrorBody::new(
                ErrorCode::InvalidRequest,
                format!("invalid request: {error}"),
            )
        };
        let raw: Raw = serde_json::from_slice(bytes).map_err(invalid)?;
        if let Some(kind) = raw.request["type"].as_str()
            && !REQUESTS.contains(&kind)
        {
            let message = format!("{kind:?} is not a request of the core");
            return Err(ErrorBody::new(ErrorCode::NotSupported, message));
        }
        Ok(Self {
            id: raw.id,
            request: serde_json::from_value(raw.request).map_err(invalid)?,
        })
    }
}

/// The state as the core tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreState {
    /// Every monitor the manager knows.
    pub outputs: Vec<CoreOutput>,
    /// Every wallpaper with sound settings.
    pub wallpapers: Vec<CoreWallpaper>,
}

/// A monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreOutput {
    /// Its name.
    pub name: String,
    /// Whether it is connected.
    pub connected: bool,
    /// The wallpaper chosen for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired: Option<CoreDesired>,
    /// How far that wallpaper is.
    pub stage: CoreStage,
    /// Whether it is paused.
    pub paused: CorePaused,
}

/// A chosen wallpaper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreDesired {
    /// Directory of its project.
    pub project: PathBuf,
    /// Directory of the preset applied over it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<PathBuf>,
}

/// How far a monitor is with its wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoreStage {
    /// The wallpaper is on screen and no change is on its way.
    Active,
    /// A change is on its way.
    Pending,
    /// It did not come up and nothing is on its way.
    Failed,
    /// Nothing to show: no wallpaper, stopped or unplugged.
    Off,
}

/// Pauses of a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CorePaused {
    /// By hand.
    pub manual: bool,
}

/// A wallpaper with sound settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreWallpaper {
    /// Directory of its project.
    pub key: PathBuf,
    /// Its sound.
    pub audio: CoreAudio,
}

/// Sound settings in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CoreAudio {
    /// Volume 0..=100.
    pub volume: u8,
    /// Mute flag.
    pub mute: bool,
}

impl CoreStage {
    fn of(output: &OutputStatus) -> Self {
        if output.desired.is_none() || !output.enabled || !output.connected {
            return Self::Off;
        }
        match output.stage {
            _ if output.transition.is_some() => Self::Pending,
            Stage::Active => Self::Active,
            Stage::RecoveryRequired => Self::Failed,
            // Nothing starts it any more until the user asks.
            Stage::Stopped if output.launches_stopped() => Self::Failed,
            // `failed` there means that a restart is due. Without a process for a moment, between the old wallpaper and
            // the new one, the change is still on its way.
            Stage::Failed
            | Stage::Stopped
            | Stage::Retiring
            | Stage::WaitingForOutput
            | Stage::PreparingContent
            | Stage::Preparing
            | Stage::Prepared
            | Stage::Activating => Self::Pending,
        }
    }
}

impl From<&Status> for CoreState {
    fn from(status: &Status) -> Self {
        Self {
            outputs: status.outputs.iter().map(CoreOutput::from).collect(),
            wallpapers: status
                .wallpapers
                .iter()
                .map(|wallpaper| CoreWallpaper {
                    key: wallpaper.key.clone(),
                    audio: CoreAudio {
                        volume: wallpaper.audio.volume.unwrap_or(0),
                        mute: wallpaper.audio.mute.unwrap_or(false),
                    },
                })
                .collect(),
        }
    }
}

impl From<&OutputStatus> for CoreOutput {
    fn from(output: &OutputStatus) -> Self {
        Self {
            name: output.name.clone(),
            connected: output.connected,
            desired: output.desired.as_ref().map(|desired| CoreDesired {
                project: desired.project.clone(),
                preset: desired.preset.clone(),
            }),
            stage: CoreStage::of(output),
            paused: CorePaused {
                manual: output.paused.manual,
            },
        }
    }
}

/// An event over the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CoreEvent {
    /// The whole state: first, and after `lagged`.
    Snapshot {
        /// The state.
        status: CoreState,
    },
    /// The state changed.
    StatusChanged {
        /// The whole new state.
        status: CoreState,
    },
    /// A wallpaper has settled on a monitor.
    WallpaperShown {
        /// The monitor.
        output: String,
        /// Directory of its project.
        project: PathBuf,
        /// Directory of the preset applied over it.
        #[serde(skip_serializing_if = "Option::is_none")]
        preset: Option<PathBuf>,
        /// JPEG of what the monitor shows.
        #[serde(skip_serializing_if = "Option::is_none")]
        picture: Option<PathBuf>,
        /// Why there is no picture.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Events were lost; a snapshot follows.
    Lagged {},
}

impl CoreEvent {
    /// `event` as the core tells it; `None`: the core does not.
    pub fn of(event: &Event) -> Option<Self> {
        Some(match event {
            Event::Snapshot { status, .. } => Self::Snapshot {
                status: status.into(),
            },
            Event::StatusChanged { status, .. } => Self::StatusChanged {
                status: status.into(),
            },
            Event::WallpaperShown {
                output,
                project,
                preset,
                picture,
                reason,
            } => Self::WallpaperShown {
                output: output.clone(),
                project: project.clone(),
                preset: preset.clone(),
                picture: picture.clone(),
                reason: reason.clone(),
            },
            Event::Lagged {} => Self::Lagged {},
            Event::Transaction { .. }
            | Event::OutputsChanged { .. }
            | Event::PropertyApplied { .. }
            | Event::Unknown => return None,
        })
    }
}

/// What a connection over the core is written.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CoreFrame {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(flatten)]
    body: CoreBody,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum CoreBody {
    Hello(ServerHello),
    Offer {
        token: u64,
    },
    Result {
        status: CoreState,
    },
    Error {
        code: ErrorCode,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        supported: Option<ProtocolRange>,
    },
    Event(CoreEvent),
}

impl CoreFrame {
    /// An event frame.
    pub fn event(event: CoreEvent) -> Self {
        Self {
            id: None,
            body: CoreBody::Event(event),
        }
    }

    /// `frame` as the core tells it; `None`: the core has no such frame.
    pub fn of(frame: &ServerFrame) -> Option<Self> {
        let (id, body) = match frame {
            ServerFrame::Hello(hello) => (None, CoreBody::Hello(hello.clone())),
            ServerFrame::Offer { id, offer } => (Some(*id), CoreBody::Offer { token: offer.token }),
            ServerFrame::Result {
                id,
                reply: Reply::Status(status) | Reply::Changed { status, .. },
            } => {
                let status = status.into();
                (Some(*id), CoreBody::Result { status })
            }
            ServerFrame::Error { id, error } => {
                let body = CoreBody::Error {
                    code: error.code,
                    message: match error.code {
                        // Ours points at values the core does not carry.
                        ErrorCode::Conflict => CHANGED_MEANWHILE.to_owned(),
                        _ => error.message.clone(),
                    },
                    supported: error.supported,
                };
                (*id, body)
            }
            ServerFrame::Event(event) => (None, CoreBody::Event(CoreEvent::of(event)?)),
            ServerFrame::Result { .. } => return None,
        };
        Some(Self { id, body })
    }
}
