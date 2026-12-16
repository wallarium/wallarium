//! Which decoder a live video starts with, and why (decision `video/vaapi-decode`).
//!
//! The choice is a pure function of what the process knows before spawning
//! anything: the host setting, whether this build has the VA-API shim, the render
//! node, whether the renderer can import dmabufs, and whether the stream is in the
//! zero-copy codec profile list. Runtime failures of the hardware decoder (codec
//! refused by the driver, import failure, a fault mid-stream) are separate
//! reasons recorded when the decoder falls back to the CPU.

use std::fmt;

/// Environment variable with the host's hardware decode setting.
pub const HWDEC_ENV: &str = "WLR_VIDEO_HWDEC";

/// Host setting for hardware video decoding (`WLR_VIDEO_HWDEC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwdecSetting {
    /// Decode on the GPU when everything below allows it, otherwise on the CPU.
    #[default]
    Auto,
    /// Always decode on the CPU.
    Off,
}

impl HwdecSetting {
    /// Parses the setting value; unset means [`HwdecSetting::Auto`].
    ///
    /// # Errors
    /// Any value other than `auto` and `off`; an unknown value is not silently
    /// treated as either.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("auto") => Ok(Self::Auto),
            Some("off") => Ok(Self::Off),
            Some(other) => Err(format!("{HWDEC_ENV}={other:?}: expected auto or off")),
        }
    }

    /// The setting of this process from [`HWDEC_ENV`].
    ///
    /// # Errors
    /// See [`HwdecSetting::parse`]; a non-UTF-8 value is an error too.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(HWDEC_ENV) {
            Ok(value) => Self::parse(Some(&value)),
            Err(std::env::VarError::NotPresent) => Ok(Self::Auto),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!("{HWDEC_ENV}: not UTF-8")),
        }
    }
}

/// Facts about the host and renderer, gathered by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwdecEnvironment {
    /// Host setting.
    pub setting: HwdecSetting,
    /// The render node for VA-API, or why there is none.
    pub render_node: Result<std::path::PathBuf, String>,
    /// The renderer's device imports dmabufs (Vulkan external memory with DRM
    /// format modifiers).
    pub dmabuf_import: bool,
}

/// Why a video decodes on the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuReason {
    /// `WLR_VIDEO_HWDEC=off`, or the caller asked for the CPU path (capture).
    Setting,
    /// Hardware decoding exists only on Linux.
    Platform,
    /// This build has no VA-API shim (no FFmpeg development files at build time).
    NotBuilt,
    /// The process has not registered a decode helper.
    NoHelper,
    /// No usable DRM render node.
    NoRenderNode,
    /// The renderer cannot import dmabufs.
    NoDmabufImport,
    /// The stream is outside the zero-copy codec profile list.
    Profile,
    /// The driver did not offer hardware decoding for this codec or profile.
    CodecUnsupported,
    /// The hardware decoder failed to start or to deliver its first frame.
    StartFailure,
    /// The hardware decoder failed after frames were shown.
    Midstream,
}

impl CpuReason {
    /// Stable token for the journal.
    pub fn token(self) -> &'static str {
        match self {
            Self::Setting => "setting-off",
            Self::Platform => "platform",
            Self::NotBuilt => "built-without-vaapi",
            Self::NoHelper => "no-helper",
            Self::NoRenderNode => "no-render-node",
            Self::NoDmabufImport => "no-dmabuf-import",
            Self::Profile => "profile-not-eligible",
            Self::CodecUnsupported => "codec-unsupported",
            Self::StartFailure => "start-failure",
            Self::Midstream => "midstream-failure",
        }
    }
}

impl fmt::Display for CpuReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.token())
    }
}

/// The decoder a video starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodePath {
    /// VA-API on this render node; frames reach the renderer as dmabufs.
    Vaapi(std::path::PathBuf),
    /// FFmpeg CLI with a VA-API hardware download.
    VaapiDownload,
    /// FFmpeg on the CPU.
    Cpu(CpuReason),
}

impl DecodePath {
    pub(crate) fn require_helper(self, available: bool) -> Self {
        match self {
            Self::Vaapi(_) if !available => Self::Cpu(CpuReason::NoHelper),
            path => path,
        }
    }
}

impl fmt::Display for DecodePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vaapi(node) => write!(f, "path=vaapi-dmabuf node={}", node.display()),
            Self::VaapiDownload => f.write_str("path=vaapi-download"),
            Self::Cpu(reason) => write!(f, "path=cpu reason={reason}"),
        }
    }
}

/// This build can decode with VA-API at all.
pub const BUILT_WITH_VAAPI: bool = cfg!(all(target_os = "linux", wlr_video_vaapi));

/// Chooses the starting decoder. `eligible` is the stream's membership in the
/// zero-copy profile (H.264 8-bit, HEVC Main/Main 10 or AV1 Main as NV12/P010
/// 4:2:0, progressive, any admitted SDR colour, square pixels, no rotation);
/// `built` is [`BUILT_WITH_VAAPI`] outside tests.
pub fn select(environment: &HwdecEnvironment, eligible: bool, built: bool) -> DecodePath {
    if environment.setting == HwdecSetting::Off {
        return DecodePath::Cpu(CpuReason::Setting);
    }
    if !cfg!(target_os = "linux") {
        return DecodePath::Cpu(CpuReason::Platform);
    }
    if !built {
        return DecodePath::Cpu(CpuReason::NotBuilt);
    }
    if !eligible {
        return DecodePath::Cpu(CpuReason::Profile);
    }
    if !environment.dmabuf_import {
        return DecodePath::Cpu(CpuReason::NoDmabufImport);
    }
    match &environment.render_node {
        Ok(node) => DecodePath::Vaapi(node.clone()),
        Err(_) => DecodePath::Cpu(CpuReason::NoRenderNode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> HwdecEnvironment {
        HwdecEnvironment {
            setting: HwdecSetting::Auto,
            render_node: Ok("/dev/dri/renderD128".into()),
            dmabuf_import: true,
        }
    }

    #[test]
    fn setting_parses_auto_and_off_and_refuses_anything_else() {
        assert_eq!(HwdecSetting::parse(None), Ok(HwdecSetting::Auto));
        assert_eq!(HwdecSetting::parse(Some("auto")), Ok(HwdecSetting::Auto));
        assert_eq!(HwdecSetting::parse(Some("off")), Ok(HwdecSetting::Off));
        for bad in ["", "on", "OFF", "vaapi"] {
            assert!(HwdecSetting::parse(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ready_host_with_eligible_stream_selects_vaapi_on_its_node() {
        assert_eq!(
            select(&ready(), true, true),
            DecodePath::Vaapi("/dev/dri/renderD128".into())
        );
        assert_eq!(
            select(&ready(), true, true).to_string(),
            "path=vaapi-dmabuf node=/dev/dri/renderD128"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_device_unsupported_profile_or_import_selects_cpu_with_reason() {
        let no_node = HwdecEnvironment {
            render_node: Err("no DRM render node".into()),
            ..ready()
        };
        assert_eq!(
            select(&no_node, true, true),
            DecodePath::Cpu(CpuReason::NoRenderNode)
        );
        assert_eq!(
            select(&ready(), false, true),
            DecodePath::Cpu(CpuReason::Profile)
        );
        let no_import = HwdecEnvironment {
            dmabuf_import: false,
            ..ready()
        };
        assert_eq!(
            select(&no_import, true, true),
            DecodePath::Cpu(CpuReason::NoDmabufImport)
        );
        assert_eq!(
            select(&ready(), true, false),
            DecodePath::Cpu(CpuReason::NotBuilt)
        );
        assert_eq!(
            select(&no_node, true, true).to_string(),
            "path=cpu reason=no-render-node"
        );
    }

    #[test]
    fn absent_helper_only_disables_the_dmabuf_path() {
        let vaapi = || DecodePath::Vaapi("/dev/dri/renderD128".into());
        assert_eq!(vaapi().require_helper(true), vaapi());
        assert_eq!(
            vaapi().require_helper(false).to_string(),
            "path=cpu reason=no-helper"
        );
        let cpu = DecodePath::Cpu(CpuReason::Profile);
        assert_eq!(
            cpu.require_helper(false),
            DecodePath::Cpu(CpuReason::Profile)
        );
    }

    #[test]
    fn off_setting_wins_over_everything() {
        let off = HwdecEnvironment {
            setting: HwdecSetting::Off,
            ..ready()
        };
        assert_eq!(
            select(&off, true, true),
            DecodePath::Cpu(CpuReason::Setting)
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn other_platforms_always_decode_on_the_cpu() {
        assert_eq!(
            select(&ready(), true, true),
            DecodePath::Cpu(CpuReason::Platform)
        );
    }
}
