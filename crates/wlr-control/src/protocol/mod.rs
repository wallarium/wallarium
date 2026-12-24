//! Typed wire schema: frames, requests, replies, events, status and desired config.
//!
//! The manager and its clients ship in one release and speak one version
//! (decision `architecture/no-backward-compatibility`). An unrecognized
//! enum value makes its frame a parse error, including in a handshake.
//! The manager also refuses unknown request fields. Tagged enums use a
//! `"type"` key with kebab-case names.

/// Stable wire spellings and serde for a closed set of codes.
macro_rules! closed_code_enum {
    ($name:ident { $($variant:ident => $code:literal,)* }) => {
        impl $name {
            /// The stable code, as sent and as serialized.
            pub fn code(&self) -> &str {
                match self {
                    $(Self::$variant => $code,)*
                }
            }

            /// The variant of `code`, if it is defined by this release.
            pub fn from_code(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.code())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Code;
                impl ::serde::de::Visitor<'_> for Code {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str(concat!("a ", stringify!($name), " code"))
                    }
                    fn visit_str<E: ::serde::de::Error>(self, code: &str) -> Result<$name, E> {
                        $name::from_code(code).ok_or_else(|| E::unknown_variant(code, &[$($code,)*]))
                    }
                }
                deserializer.deserialize_str(Code)
            }
        }
    };
}

mod assignment;
mod capability;
mod change;
pub mod core;
mod envelope;
mod error_code;
mod event;
mod inspect;
mod outputs;
mod placement;
mod playback_rate;
mod problem;
mod property;
mod reply;
mod request;
mod status;
mod strict;

pub use assignment::{
    Assignment, ComboValue, DESIRED_VERSION, Dependency, DesiredConfig, FpsMode, IdlePolicy,
    MAX_OUTPUT_NAME_BYTES, MAX_OUTPUTS, ManagerAudio, ManagerPower, ManagerSettings, OutputPower,
    POINTER_TOGGLE_VERSION, PowerMode, PowerPolicy, PresentationMode, PropertyValue,
    RecentWallpapers, SHARED_PROCESSES_VERSION, VideoColor, WALLPAPER_AUDIO_VERSION,
    WallpaperAudio, WallpaperSettings, WebRendererPolicy, WebSettings, valid_output_name,
};
pub use assignment::{FPS_RANGE, MAX_FPS};
pub use capability::{Capability, CapabilityParseError};
pub use change::{Keys, MonitorsChange, RefusedKey, SettingsChange, WallpaperChange};
pub use envelope::{
    CORE_VERSION, ClientFrame, ClientHello, Contract, Offer, PROTOCOL_VERSION, ProtocolRange,
    ServerFrame, ServerHello,
};
pub use error_code::{ErrorBody, ErrorCode, MAX_ERROR_MESSAGE_BYTES};
pub use event::{Applied, Event, TransactionPhase};
pub use inspect::{
    Inspect, PlaybackRateSupport, ProjectKind, SharedSupport, Support, Verdict,
    WallpaperCapabilities,
};
pub use outputs::{LogicalGeometry, OutputInfo, PhysicalSize, Transform};
pub use placement::{Fit, FitSupport, Position, PositionError};
pub use playback_rate::{PLAYBACK_RATE_VERSION, PlaybackRate, PlaybackRateError};
pub use problem::{MAX_PROBLEM_MESSAGE_BYTES, Problem, ProblemCode};
pub use property::{
    AppliedNote, ComboOption, LiveOutcome, PropertyKind, PropertySchema, RejectionCode, ValueSource,
};
pub use reply::{PropertyOutcome, Reply, WallpaperAudioApplied, WithoutEffect};
pub use request::{
    ApplyMode, DesktopMode, Execution, OutputAssignments, OutputSet, OutputSetError, Request,
    Target,
};
pub use status::{
    AbsentCode, AbsentWallpaper, AnalysisState, AnalysisUnavailableCode, AudioMuteReason,
    AudioState, AudioStatus, ConfigProblem, ConfigState, ConfigStatus, DesktopManager,
    DesktopPolicyStatus, DesktopStacking, EarlierText, EarlierTextCause, FrameSource, FrameStats,
    InstallationStatus, KindStatus, OutputStatus, PageProblem, PageProblemCode, PageStatus,
    ParkedWallpaper, PauseState, PowerEffect, PowerState, ProcessId, ProcessKind, ProcessRestart,
    ProcessStatus, RejectedAssignment, RejectedCode, RestartState, SeparateReason, SoundStatus,
    StackingRule, StackingWarning, Stage, Status, Transition, UnavailableCode, WallpaperStatus,
};
pub use strict::{parse_assignment, parse_manager_settings};

/// Shape violation of a frame whose JSON was otherwise valid.
///
/// Surfaces through `serde_json::Error` (its `Display` becomes the message).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShapeError(pub(crate) &'static str);

impl std::fmt::Display for ShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Upper bound for the short human-readable identifiers `client` and `server`.
pub(crate) const MAX_LABEL_BYTES: usize = 128;

/// A label is 1..=128 bytes without control characters.
pub(crate) fn valid_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_LABEL_BYTES && !value.chars().any(char::is_control)
}
