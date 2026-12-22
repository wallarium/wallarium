//! Wire format between the hardware decode helper and its owner.
//!
//! The helper speaks the CLI decoder's transport so that `Decoder` keeps one
//! timing path: framecrc lines on stderr (timebase, dimensions, then one packet
//! line per frame whose size is [`RECORD_BYTES`] and whose checksum is the
//! Adler-32 of the record), and on stdout — a Unix stream socket — one fixed
//! [`Record`] per frame with its dmabuf descriptors (SCM_RIGHTS) on the first byte.
//! The owner writes 8-byte little-endian frame ids back on the same socket to
//! release frames.

use std::{ffi::OsString, path::PathBuf};

use crate::{VideoError, frame::Yuv420Format};

/// Size of one frame record on stdout.
pub const RECORD_BYTES: usize = 64;
const MAGIC: u32 = 0x574C_4844; // "WLHD"
/// Dmabuf objects (descriptors) one frame may carry.
pub const MAX_OBJECTS: usize = 4;
/// Record codes of [`Record::format`].
const FORMAT_NV12: u8 = 0;
const FORMAT_P010: u8 = 1;

/// Upper bound on the number of unreleased frames in one helper.
pub const MAX_HELD_LIMIT: usize = 10;
/// One future frame, up to two frames still sampled by the renderer, and one in transit.
pub const RESERVED: usize = 4;

/// Parsed helper arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct Arguments {
    pub node: PathBuf,
    /// Driver interfaces to try until one gives a frame, best first.
    pub interfaces: Vec<Interface>,
    /// How many frames the helper may hold before waiting for a release.
    pub max_held: usize,
    /// Absolute source PTS (ns) of the first frame to publish.
    pub seek_ns: Option<i64>,
    /// Repeat the input, shifting each repetition by this many timebase ticks.
    pub loop_ticks: Option<i64>,
}

impl Arguments {
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args = vec![
            "--node".into(),
            self.node.clone().into_os_string(),
            "--interfaces".into(),
            self.interfaces
                .iter()
                .map(|interface| interface.token())
                .collect::<Vec<_>>()
                .join(",")
                .into(),
            "--max-held".into(),
            self.max_held.to_string().into(),
        ];
        if let Some(seek) = self.seek_ns {
            args.extend(["--seek-ns".into(), seek.to_string().into()]);
        }
        if let Some(ticks) = self.loop_ticks {
            args.extend(["--loop-ticks".into(), ticks.to_string().into()]);
        }
        args
    }

    pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut node = None;
        let mut interfaces = None;
        let mut max_held = None;
        let mut seek_ns = None;
        let mut loop_ticks = None;
        while let Some(flag) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| format!("{flag:?} needs a value"))?;
            let number = |value: &OsString| {
                value
                    .to_str()
                    .and_then(|text| text.parse::<i64>().ok())
                    .ok_or_else(|| format!("{flag:?}: not an integer"))
            };
            match flag.to_str() {
                Some("--node") => node = Some(PathBuf::from(value)),
                Some("--interfaces") => {
                    interfaces = Some(
                        value
                            .to_str()
                            .and_then(|list| list.split(',').map(Interface::from_token).collect())
                            .ok_or("--interfaces: unknown decode interface")?,
                    );
                }
                Some("--max-held") => {
                    let held = usize::try_from(number(&value)?)
                        .ok()
                        .filter(|held| (1..=MAX_HELD_LIMIT).contains(held))
                        .ok_or_else(|| format!("--max-held must be in 1..={MAX_HELD_LIMIT}"))?;
                    max_held = Some(held);
                }
                Some("--seek-ns") => seek_ns = Some(number(&value)?),
                Some("--loop-ticks") => {
                    loop_ticks = Some(number(&value)?).filter(|ticks| *ticks > 0);
                    if loop_ticks.is_none() {
                        return Err("--loop-ticks must be positive".into());
                    }
                }
                _ => return Err(format!("unknown argument {flag:?}")),
            }
        }
        Ok(Self {
            node: node.ok_or("--node is required")?,
            interfaces: interfaces.ok_or("--interfaces is required")?,
            max_held: max_held.ok_or("--max-held is required")?,
            seek_ns,
            loop_ticks,
        })
    }
}

/// The driver interface the helper decodes through, named by its
/// `#interface 0:` header line (decision `video/nvidia-vulkan-video`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
    Vaapi,
    VulkanVideo,
}

impl Interface {
    /// The interfaces of a kernel driver, best first. The NVIDIA driver has no
    /// VA-API of its own, only a translation to CUDA with a copy of every
    /// frame: Vulkan Video is its native interface.
    pub(crate) fn of_driver(driver: &str) -> Vec<Self> {
        match driver {
            "nvidia" => vec![Self::VulkanVideo, Self::Vaapi],
            _ => vec![Self::Vaapi],
        }
    }

    /// Stable token of the header line and the journal.
    pub fn token(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::VulkanVideo => "vulkan-video",
        }
    }

    pub(crate) fn from_token(token: &str) -> Option<Self> {
        [Self::Vaapi, Self::VulkanVideo]
            .into_iter()
            .find(|interface| interface.token() == token)
    }
}

/// Exit status of the helper; the owner maps it to a fallback reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Usage = 2,
    CodecUnsupported = 3,
    Device = 4,
    Layout = 5,
    Failure = 6,
    /// The system has no FFmpeg libraries of a major the helper was built for.
    FfmpegLibraries = 7,
}

impl Exit {
    pub fn from_code(code: Option<i32>) -> Option<Self> {
        [
            Self::Usage,
            Self::CodecUnsupported,
            Self::Device,
            Self::Layout,
            Self::Failure,
            Self::FfmpegLibraries,
        ]
        .into_iter()
        .find(|exit| code == Some(*exit as i32))
    }
}

/// One plane of a frame: which received object, where, and its row pitch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneRecord {
    pub object: u8,
    pub offset: u32,
    pub pitch: u32,
}

/// Fixed description of one hardware frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub objects: u8,
    /// Sample layout of both planes.
    pub format: Yuv420Format,
    /// Y, then interleaved CbCr.
    pub planes: [PlaneRecord; 2],
}

impl Record {
    pub fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut bytes = [0; RECORD_BYTES];
        bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4] = self.objects;
        bytes[5] = match self.format {
            Yuv420Format::Nv12 => FORMAT_NV12,
            Yuv420Format::P010 => FORMAT_P010,
        };
        bytes[8..16].copy_from_slice(&self.id.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.width.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.height.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.modifier.to_le_bytes());
        for (index, plane) in self.planes.iter().enumerate() {
            let at = 32 + index * 12;
            bytes[at] = plane.object;
            bytes[at + 4..at + 8].copy_from_slice(&plane.offset.to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&plane.pitch.to_le_bytes());
        }
        bytes
    }

    /// Validates a record against the probed extent and the format the owner
    /// expects: two planes inside the received objects, pitches at least the row
    /// bytes. A frame of another extent or format ends the stream as unsupported.
    pub fn decode(
        bytes: &[u8],
        width: u32,
        height: u32,
        format: Yuv420Format,
    ) -> Result<Self, VideoError> {
        let bytes: &[u8; RECORD_BYTES] = bytes
            .try_into()
            .map_err(|_| VideoError::Protocol("hardware frame record size"))?;
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4"));
        let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8"));
        if u32_at(0) != MAGIC {
            return Err(VideoError::Protocol("hardware frame record magic"));
        }
        let record = Self {
            id: u64_at(8),
            width: u32_at(16),
            height: u32_at(20),
            modifier: u64_at(24),
            objects: bytes[4],
            format: match bytes[5] {
                FORMAT_NV12 => Yuv420Format::Nv12,
                FORMAT_P010 => Yuv420Format::P010,
                _ => return Err(VideoError::Protocol("hardware frame format")),
            },
            planes: [0, 1].map(|index| {
                let at = 32 + index * 12;
                PlaneRecord {
                    object: bytes[at],
                    offset: u32_at(at + 4),
                    pitch: u32_at(at + 8),
                }
            }),
        };
        if record.width != width || record.height != height {
            return Err(VideoError::Unsupported("dynamic video dimensions"));
        }
        if record.format != format {
            return Err(VideoError::Unsupported("hardware frame format change"));
        }
        if record.objects == 0 || usize::from(record.objects) > MAX_OBJECTS {
            return Err(VideoError::Protocol("hardware frame object count"));
        }
        if record
            .planes
            .iter()
            .any(|plane| plane.object >= record.objects)
        {
            return Err(VideoError::Protocol("hardware frame plane object"));
        }
        // Luma and chroma rows both hold `width` samples (chroma: two per pair).
        let row_bytes = u64::from(width) * format.sample_bytes() as u64;
        if record
            .planes
            .iter()
            .any(|plane| u64::from(plane.pitch) < row_bytes)
        {
            return Err(VideoError::Protocol("hardware frame plane pitch"));
        }
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_round_trip_and_refuse_malformed_input() {
        let arguments = Arguments {
            node: "/dev/dri/renderD128".into(),
            interfaces: Interface::of_driver("nvidia"),
            max_held: 5,
            seek_ns: Some(-5),
            loop_ticks: Some(900_000),
        };
        assert_eq!(
            Arguments::parse(arguments.to_args().into_iter()).unwrap(),
            arguments
        );
        assert!(Arguments::parse(std::iter::empty()).is_err());
        assert!(Arguments::parse(["--node".into()].into_iter()).is_err());
        for (flag, value) in [
            ("--seek-ns", "x"),
            ("--loop-ticks", "0"),
            ("--interfaces", "vaapi,nvdec"),
            ("--interfaces", ""),
            ("--other", "1"),
        ] {
            let bad = [
                "--node",
                "/dev/dri/renderD128",
                "--interfaces",
                "vaapi",
                "--max-held",
                "5",
                flag,
                value,
            ];
            assert!(
                Arguments::parse(bad.into_iter().map(OsString::from)).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn only_the_nvidia_driver_starts_with_vulkan_video() {
        assert_eq!(
            Interface::of_driver("nvidia"),
            [Interface::VulkanVideo, Interface::Vaapi]
        );
        for driver in ["i915", "xe", "amdgpu", "nouveau"] {
            assert_eq!(Interface::of_driver(driver), [Interface::Vaapi]);
        }
    }

    #[test]
    fn max_held_is_required_and_bounded() {
        let node = ["--node", "/dev/dri/renderD128", "--interfaces", "vaapi"];
        assert!(Arguments::parse(node.into_iter().map(OsString::from)).is_err());
        for max_held in [0, 1, MAX_HELD_LIMIT, MAX_HELD_LIMIT + 1] {
            let value = max_held.to_string();
            let args = node.into_iter().chain(["--max-held", value.as_str()]);
            let parsed = Arguments::parse(args.map(OsString::from));
            if (1..=MAX_HELD_LIMIT).contains(&max_held) {
                assert_eq!(parsed.unwrap().max_held, max_held);
            } else {
                assert!(parsed.is_err(), "accepted --max-held {max_held}");
            }
        }
    }

    fn record() -> Record {
        Record {
            id: 7,
            width: 3840,
            height: 2160,
            modifier: 0x0100_0000_0000_0009,
            objects: 1,
            format: Yuv420Format::Nv12,
            planes: [
                PlaneRecord {
                    object: 0,
                    offset: 0,
                    pitch: 3840,
                },
                PlaneRecord {
                    object: 0,
                    offset: 3840 * 2176,
                    pitch: 3840,
                },
            ],
        }
    }

    #[test]
    fn record_round_trips_and_rejects_inconsistent_frames() {
        const NV12: Yuv420Format = Yuv420Format::Nv12;
        let bytes = record().encode();
        assert_eq!(Record::decode(&bytes, 3840, 2160, NV12).unwrap(), record());
        assert!(Record::decode(&bytes[..63], 3840, 2160, NV12).is_err());
        assert!(matches!(
            Record::decode(&bytes, 1920, 1080, NV12),
            Err(VideoError::Unsupported(_))
        ));
        let mut bad = bytes;
        bad[0] ^= 1;
        assert!(Record::decode(&bad, 3840, 2160, NV12).is_err());
        let mut unknown_format = bytes;
        unknown_format[5] = 2;
        assert!(matches!(
            Record::decode(&unknown_format, 3840, 2160, NV12),
            Err(VideoError::Protocol(_))
        ));
        for broken in [
            Record {
                objects: 0,
                ..record()
            },
            Record {
                objects: 5,
                ..record()
            },
        ] {
            assert!(Record::decode(&broken.encode(), 3840, 2160, NV12).is_err());
        }
        let mut outside = record();
        outside.planes[1].object = 1;
        assert!(Record::decode(&outside.encode(), 3840, 2160, NV12).is_err());
        let mut narrow = record();
        narrow.planes[0].pitch = 3839;
        assert!(Record::decode(&narrow.encode(), 3840, 2160, NV12).is_err());
    }

    #[test]
    fn p010_records_need_two_bytes_per_sample_and_the_expected_format() {
        const P010: Yuv420Format = Yuv420Format::P010;
        let mut p010 = record();
        p010.format = P010;
        for plane in &mut p010.planes {
            plane.pitch = 2 * 3840;
        }
        let bytes = p010.encode();
        assert_eq!(Record::decode(&bytes, 3840, 2160, P010).unwrap(), p010);
        // A P010 frame where the owner expects NV12 (and back) is a format change.
        assert!(matches!(
            Record::decode(&bytes, 3840, 2160, Yuv420Format::Nv12),
            Err(VideoError::Unsupported(_))
        ));
        assert!(matches!(
            Record::decode(&record().encode(), 3840, 2160, P010),
            Err(VideoError::Unsupported(_))
        ));
        let mut narrow = p010;
        narrow.planes[1].pitch = 2 * 3840 - 1;
        assert!(Record::decode(&narrow.encode(), 3840, 2160, P010).is_err());
    }

    #[test]
    fn exit_codes_map_back_and_success_is_not_a_failure() {
        assert_eq!(Exit::from_code(Some(3)), Some(Exit::CodecUnsupported));
        assert_eq!(Exit::from_code(Some(6)), Some(Exit::Failure));
        assert_eq!(Exit::from_code(Some(7)), Some(Exit::FfmpegLibraries));
        assert_eq!(Exit::from_code(Some(0)), None);
        assert_eq!(Exit::from_code(None), None);
    }
}
