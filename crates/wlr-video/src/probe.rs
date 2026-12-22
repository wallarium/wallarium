//! Restrict video metadata and construct a filter from trusted color tokens.

use std::{fs::File, process::Command, time::Duration};

use serde_json::Value;

use crate::{VideoError, process};

/// Per-frame cap includes 3840×2160 while limiting CPU/upload allocations to 32 MiB.
pub(crate) const MAX_PIXELS: u64 = 8_388_608;
/// Demuxers admitted for video input (FFmpeg `-f` list), CLI and hardware helper alike.
pub const FORMATS: &str = "mov,matroska,webm,avi";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deinterlace {
    Progressive,
    TopFirst,
    BottomFirst,
}

impl Deinterlace {
    fn from_stream(stream: &Value) -> Result<Self, VideoError> {
        match &stream["field_order"] {
            Value::Null => Ok(Self::Progressive),
            Value::String(order) => match order.as_str() {
                "unknown" | "progressive" => Ok(Self::Progressive),
                // Pinned FFmpeg convention: TT/TB are top-first, BB/BT bottom-first.
                // This follows decoded-frame practice, not the disputed enum prose.
                // FFmpeg 946fcce07b6dcd0331c8cc609192aeff5e1924f8,
                // fftools/ffmpeg_enc.c:285-294.
                "tt" | "tb" => Ok(Self::TopFirst),
                "bb" | "bt" => Ok(Self::BottomFirst),
                _ => Err(VideoError::Unsupported("unrecognized video field order")),
            },
            _ => Err(VideoError::Protocol(
                "probe field_order must be string or null",
            )),
        }
    }
}

/// Association of decoded RGBA8 color channels with alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoAlphaMode {
    /// Every output pixel has alpha255.
    Opaque,
    /// Unassociated encoded-sRGB output; SAR may temporarily premultiply internally.
    Straight,
}

/// Closed color vocabulary: every admitted value and its canonical FFmpeg token.
/// Tokens come only from these tables, never from probe output.
trait ColorToken: Copy + PartialEq + 'static {
    fn token(self) -> &'static str;
}

impl ColorToken for &'static str {
    fn token(self) -> &'static str {
        self
    }
}

macro_rules! color_vocabulary {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident => $token:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)+
        }
        impl $name {
            const ALL: &'static [Self] = &[$(Self::$variant,)+];
        }
        impl ColorToken for $name {
            fn token(self) -> &'static str {
                match self {
                    $(Self::$variant => $token,)+
                }
            }
        }
    };
}

color_vocabulary! {
    /// Y'CbCr matrix of an admitted SDR source.
    YuvMatrix {
        /// ITU-R BT.709.
        Bt709 => "bt709",
        /// SMPTE 170M (BT.601 coefficients).
        Smpte170m => "smpte170m",
        /// ITU-R BT.470 System B/G (BT.601 coefficients).
        Bt470bg => "bt470bg",
        /// ITU-R BT.2020 non-constant luminance.
        Bt2020Ncl => "bt2020nc",
    }
}

color_vocabulary! {
    /// SDR transfer characteristics of an admitted source.
    YuvTransfer {
        /// ITU-R BT.709.
        Bt709 => "bt709",
        /// SMPTE 170M.
        Smpte170m => "smpte170m",
        /// ITU-R BT.470 System B/G: a pure 2.8 gamma.
        Gamma28 => "bt470bg",
        /// IEC 61966-2-1 sRGB.
        Srgb => "iec61966-2-1",
        /// ITU-R BT.2020 for 10-bit systems.
        Bt2020_10 => "bt2020-10",
        /// ITU-R BT.2020 for 12-bit systems.
        Bt2020_12 => "bt2020-12",
    }
}

color_vocabulary! {
    /// Colour primaries of an admitted source; all share the D65 white point.
    YuvPrimaries {
        /// ITU-R BT.709.
        Bt709 => "bt709",
        /// SMPTE 170M.
        Smpte170m => "smpte170m",
        /// ITU-R BT.470 System B/G.
        Bt470bg => "bt470bg",
        /// ITU-R BT.2020.
        Bt2020 => "bt2020",
    }
}

color_vocabulary! {
    /// Code range of an admitted source.
    YuvRange {
        /// Studio swing (`tv`).
        Limited => "tv",
        /// Every code is a level (`pc`).
        Full => "pc",
    }
}

/// Effective YUV source interpretation, resolved once during admission: SDR,
/// which the CPU graph and the GPU conversion both follow, or HDR, which only the
/// GPU conversion takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedYuvColor {
    /// SDR: any admitted matrix, transfer and primaries.
    Sdr(SdrYuvColor),
    /// BT.2100 PQ or HLG.
    Hdr(HdrYuvColor),
}

/// SDR interpretation; untagged fields take the documented defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdrYuvColor {
    /// Y'CbCr matrix.
    pub matrix: YuvMatrix,
    /// Transfer characteristics.
    pub transfer: YuvTransfer,
    /// Colour primaries.
    pub primaries: YuvPrimaries,
    /// Code range.
    pub range: YuvRange,
}

/// HDR interpretation. The transfers of ITU-R BT.2100 come only with its BT.2020
/// NCL matrix and BT.2020 primaries, so they carry neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrYuvColor {
    /// BT.2100 PQ (`smpte2084`).
    Pq {
        /// Code range.
        range: YuvRange,
        /// Static peak of the content in cd/m², 100..=10000: MaxCLL, else the
        /// mastering display peak, else 1000.
        source_peak: u16,
    },
    /// BT.2100 HLG (`arib-std-b67`).
    Hlg {
        /// Code range.
        range: YuvRange,
    },
}

/// Bounds of the PQ source peak, cd/m²: the SDR reference range up to the PQ maximum.
const PQ_PEAK: std::ops::RangeInclusive<u16> = 100..=10000;
/// PQ source peak when neither content light level nor mastering metadata states one.
const PQ_DEFAULT_PEAK: u64 = 1000;

impl ResolvedYuvColor {
    /// BT.709 matrix, transfer and primaries in limited range.
    pub const BT709_LIMITED: Self = Self::Sdr(SdrYuvColor {
        matrix: YuvMatrix::Bt709,
        transfer: YuvTransfer::Bt709,
        primaries: YuvPrimaries::Bt709,
        range: YuvRange::Limited,
    });

    fn resolve(
        stream: &Value,
        height: u64,
        pixel_format: &str,
        assumptions: &mut Vec<&'static str>,
    ) -> Result<Self, VideoError> {
        let hd = height > 576;
        let matrix = chosen(
            token(stream, "color_space"),
            if hd {
                YuvMatrix::Bt709
            } else {
                YuvMatrix::Smpte170m
            },
            YuvMatrix::ALL,
            if hd {
                "untagged HD matrix assumed BT.709"
            } else {
                "untagged SD matrix assumed BT.601"
            },
            assumptions,
        )?;
        // The BT.2100 transfers select HDR; every other transfer stays in the SDR vocabulary.
        let hdr = matches!(
            token(stream, "color_transfer"),
            "smpte2084" | "arib-std-b67"
        );
        let transfer = if hdr {
            None
        } else {
            Some(chosen(
                token(stream, "color_transfer"),
                if hd {
                    YuvTransfer::Bt709
                } else {
                    YuvTransfer::Smpte170m
                },
                YuvTransfer::ALL,
                "untagged YUV transfer assumed BT.709/BT.601 SDR",
                assumptions,
            )?)
        };
        let primaries = chosen(
            token(stream, "color_primaries"),
            if hd {
                YuvPrimaries::Bt709
            } else {
                YuvPrimaries::Smpte170m
            },
            YuvPrimaries::ALL,
            "untagged YUV primaries assumed BT.709/BT.601 by height",
            assumptions,
        )?;
        let range = chosen(
            token(stream, "color_range"),
            if pixel_format.starts_with("yuvj") {
                YuvRange::Full
            } else {
                YuvRange::Limited
            },
            YuvRange::ALL,
            "untagged YUV range assumed limited (full for yuvj)",
            assumptions,
        )?;
        // BT.2020 is admitted only as a whole: its matrix without its primaries
        // (or the reverse) is a mistagged or unknown source, not a defaultable one.
        if (matrix == YuvMatrix::Bt2020Ncl) != (primaries == YuvPrimaries::Bt2020) {
            return Err(VideoError::Unsupported(
                "BT.2020 matrix and primaries must be tagged together",
            ));
        }
        if let Some(transfer) = transfer {
            return Ok(Self::Sdr(SdrYuvColor {
                matrix,
                transfer,
                primaries,
                range,
            }));
        }
        if matrix != YuvMatrix::Bt2020Ncl {
            return Err(VideoError::Unsupported(
                "HDR transfer requires the BT.2020 NCL matrix and BT.2020 primaries",
            ));
        }
        if !matches!(pixel_format, "yuv420p10le" | "p010le")
            || token(stream, "field_order") != "progressive"
        {
            return Err(VideoError::Unsupported(
                "HDR video must be progressive 10-bit 4:2:0",
            ));
        }
        Ok(Self::Hdr(match token(stream, "color_transfer") {
            "smpte2084" => HdrYuvColor::Pq {
                range,
                source_peak: pq_peak(stream)?,
            },
            _ => HdrYuvColor::Hlg { range },
        }))
    }
}

impl SdrYuvColor {
    /// The CPU graph to RGBA. The output keeps the source's transfer
    /// characteristics: encoded SDR values are shown as they are (decision
    /// `video/sdr-transfer-kept`).
    fn cpu_filter(self, pixel_format: &str) -> String {
        const TO_RGBA: &str =
            "scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba";
        // `colorspace` has nothing to convert here, and its frame copy refuses
        // yuvj444p for yuv444p (EINVAL, FFmpeg n9.1 vf_colorspace.c:840).
        if matches!(pixel_format, "yuv444p" | "yuvj444p")
            && self.matrix == YuvMatrix::Bt709
            && self.primaries == YuvPrimaries::Bt709
            && self.range == YuvRange::Full
        {
            return TO_RGBA.to_owned();
        }
        let (matrix, transfer, primaries, range) = (
            self.matrix.token(),
            self.transfer.token(),
            self.primaries.token(),
            self.range.token(),
        );
        format!(
            "colorspace=ispace={matrix}:itrc={transfer}:iprimaries={primaries}:irange={range}:all=bt709:trc={transfer}:range=pc:format=yuv444p,{TO_RGBA}"
        )
    }
}

/// The PQ source peak in cd/m² from the stream's static HDR metadata (side data
/// admitted by `geometry`): MaxCLL when positive, else the mastering display
/// peak when positive, else [`PQ_DEFAULT_PEAK`]; bounded to [`PQ_PEAK`].
fn pq_peak(stream: &Value) -> Result<u16, VideoError> {
    let malformed = || VideoError::Protocol("HDR static metadata value");
    let mut content = None;
    let mut mastering = None;
    for item in stream["side_data_list"].as_array().into_iter().flatten() {
        match item["side_data_type"].as_str() {
            Some(CONTENT_LIGHT_LEVEL) => {
                // ffprobe prints MaxCLL as an integer.
                content = match &item["max_content"] {
                    Value::Null => None,
                    value => Some(value.as_u64().ok_or_else(malformed)?),
                };
            }
            Some(MASTERING_DISPLAY) => {
                // ffprobe prints the mastering peak as a rational, e.g. "4000/1".
                mastering = match &item["max_luminance"] {
                    Value::Null => None,
                    value => {
                        let (numerator, denominator) = value
                            .as_str()
                            .and_then(|text| text.split_once('/'))
                            .and_then(|(n, d)| {
                                Some((n.parse::<u64>().ok()?, d.parse::<u64>().ok()?))
                            })
                            .filter(|(_, d)| (1..=1 << 32).contains(d))
                            .ok_or_else(malformed)?;
                        Some(numerator.saturating_add(denominator / 2) / denominator)
                    }
                };
            }
            _ => {}
        }
    }
    let peak = [content, mastering]
        .into_iter()
        .flatten()
        .find(|peak| *peak > 0)
        .unwrap_or(PQ_DEFAULT_PEAK);
    let bounded = peak.clamp(u64::from(*PQ_PEAK.start()), u64::from(*PQ_PEAK.end()));
    Ok(u16::try_from(bounded).expect("bounded by PQ_PEAK"))
}

/// Side data type of the display transform.
pub(crate) const DISPLAY_MATRIX: &str = "Display Matrix";
/// Side data types of static HDR metadata, admitted alongside the display matrix.
pub(crate) const CONTENT_LIGHT_LEVEL: &str = "Content light level metadata";
pub(crate) const MASTERING_DISPLAY: &str = "Mastering display metadata";

/// How a stream reaches the screen: its CPU graph to RGBA and, for Y'CbCr, the
/// colour of the 4:2:0 output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Conversion {
    /// Packed or planar RGB: only the CPU graph.
    Rgb { filter: String },
    /// SDR Y'CbCr: the CPU graph, or 4:2:0 planes in `color`.
    Yuv { color: SdrYuvColor, filter: String },
    /// HDR Y'CbCr: only 4:2:0 P010 planes for the GPU tone mapping.
    Hdr { color: HdrYuvColor },
}

/// Validated, fixed-extent video information, independent of GPU resources.
#[derive(Debug, Clone)]
pub struct VideoInfo {
    /// Validated output alpha association, fixed for this decoder.
    pub alpha: VideoAlphaMode,
    /// Width in square pixels; dynamic extent changes are rejected.
    pub width: u32,
    /// Height in square pixels.
    pub height: u32,
    /// Video codec name reported by the trusted probe.
    pub codec: String,
    /// Container duration if present; actual loop end follows decoded EOF.
    pub duration: Option<Duration>,
    /// Signed source header start, used as an advisory seek origin.
    pub source_start_ns: Option<i64>,
    /// Encoded stream header duration, not a decoded EOF/cycle proof.
    pub stream_duration: Option<Duration>,
    /// Explicit defaults applied where the source omitted color metadata.
    pub color_assumptions: Vec<&'static str>,
    pub(crate) sample_aspect: crate::geometry::SampleAspect,
    pub(crate) conversion: Conversion,
    pub(crate) deinterlace: Deinterlace,
    /// Packet count of the stream header (`nb_frames`, MP4/MOV only): FFmpeg's
    /// loop shift follows packets, so a pass that decodes fewer frames than this
    /// does not measure it (decision `video/stream-loop-with-spare-pass`).
    pub(crate) packets: Option<u64>,
}

impl VideoInfo {
    // FFmpeg946fcce libvpxdec.c:121-129,234-296,332-376: both decoders
    // preserve Matroska BlockAdditional alpha. No opaque fallback on failure.
    pub(crate) fn libvpx_alpha_decoder(&self) -> Option<&'static str> {
        if self.alpha != VideoAlphaMode::Straight {
            return None;
        }
        match self.codec.as_str() {
            "vp8" => Some("libvpx"),
            "vp9" => Some("libvpx-vp9"),
            _ => None,
        }
    }

    pub(crate) fn configure_input_decoder(&self, command: &mut Command) {
        if let Some(decoder) = self.libvpx_alpha_decoder() {
            command.args(["-c:v", decoder]);
        }
    }

    /// The CPU graph to RGBA; HDR sources have none and are refused here.
    pub(crate) fn rgba_filter(&self) -> Result<&str, VideoError> {
        match &self.conversion {
            Conversion::Rgb { filter } | Conversion::Yuv { filter, .. } => Ok(filter),
            Conversion::Hdr { .. } => Err(VideoError::Unsupported(
                "HDR video needs the GPU colour conversion",
            )),
        }
    }

    /// The colour of 4:2:0 output; `None` for RGB sources.
    pub(crate) fn yuv_color(&self) -> Option<ResolvedYuvColor> {
        match self.conversion {
            Conversion::Rgb { .. } => None,
            Conversion::Yuv { color, .. } => Some(ResolvedYuvColor::Sdr(color)),
            Conversion::Hdr { color } => Some(ResolvedYuvColor::Hdr(color)),
        }
    }

    pub(crate) fn decode_filter(&self, seek: Option<i64>) -> Result<String, VideoError> {
        let filter = self.rgba_filter()?;
        let trim = seek
            .map(|pts| format!("trim=start={:.9},", pts as f64 / 1e9))
            .unwrap_or_default();
        let deinterlace = match self.deinterlace {
            Deinterlace::Progressive => "",
            Deinterlace::TopFirst => "bwdif=mode=send_field:parity=tff:deint=all,",
            Deinterlace::BottomFirst => "bwdif=mode=send_field:parity=bff:deint=all,",
        };
        // For interlaced seeks the decoder's preroll must reach bwdif before
        // trimming, so the first retained field has preceding temporal history.
        Ok(format!("{deinterlace}{trim}{filter}"))
    }

    pub(crate) fn encoder_time_base(&self) -> &'static str {
        match self.deinterlace {
            Deinterlace::Progressive => "demux",
            Deinterlace::TopFirst | Deinterlace::BottomFirst => "filter",
        }
    }
}

pub(crate) fn local_file(file: &File) -> Result<(), VideoError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(VideoError::Unsupported(
            "video input must be a regular file",
        ));
    }
    if metadata.len() == 0 || metadata.len() > 8 * 1024 * 1024 * 1024 {
        return Err(VideoError::Limit("video file size"));
    }
    Ok(())
}

/// Header-only metadata facts, independent of current decoder admission.
/// Missing requested fields are represented by JSON null.
/// No playback decoder loop/frame sampling is requested; bounded ffprobe analysis
/// may parse/decode internally.
#[derive(Debug, Clone)]
pub struct VideoMetadata {
    raw: Value,
}
impl VideoMetadata {
    /// Fixed allowlisted ffprobe facts, with explicit nulls for absent fields.
    pub fn facts(&self) -> &Value {
        &self.raw
    }
    /// Different positive header rates suggest VFR; equal/missing rates remain unknown.
    /// This is never a CFR or actual decoded-timing proof.
    pub fn vfr_header_candidate(&self) -> Option<bool> {
        let stream = &self.raw["streams"][0];
        let rate = |key: &str| -> Option<(u64, u64)> {
            let (a, b) = stream[key].as_str()?.split_once('/')?;
            let (a, b) = (a.parse::<u64>().ok()?, b.parse::<u64>().ok()?);
            (a > 0 && b > 0).then_some((a, b))
        };
        let (a, b) = (rate("avg_frame_rate")?, rate("r_frame_rate")?);
        (u128::from(a.0) * u128::from(b.1) != u128::from(b.0) * u128::from(a.1)).then_some(true)
    }
    /// Apply the existing container and RGBA decoder admission policy: HDR,
    /// which only the GPU conversion takes, is refused.
    ///
    /// # Errors
    /// Unsupported container/color/transform/aspect and bounded extent errors remain explicit.
    pub fn admit_sdr(&self) -> Result<VideoInfo, VideoError> {
        if self.raw["streams"]
            .as_array()
            .is_none_or(|streams| streams.is_empty())
        {
            return Err(VideoError::Unsupported("input contains no video stream"));
        }
        let format = self.raw["format"]["format_name"]
            .as_str()
            .unwrap_or("unknown");
        if !format
            .split(',')
            .any(|name| FORMATS.split(',').any(|allowed| name == allowed))
        {
            return Err(VideoError::Unsupported(
                "video container outside current whitelist",
            ));
        }
        rgba(admit(&self.raw)?)
    }
}

const STREAM_FIELDS: &str = "start_time,duration,codec_name,codec_long_name,profile,level,width,height,coded_width,coded_height,pix_fmt,bits_per_raw_sample,chroma_location,sample_aspect_ratio,display_aspect_ratio,field_order,color_space,color_range,color_transfer,color_primaries,time_base,avg_frame_rate,r_frame_rate,nb_frames";
const SIDE_FIELDS: &str = "side_data_type,displaymatrix,rotation,red_x,red_y,green_x,green_y,blue_x,blue_y,white_point_x,white_point_y,min_luminance,max_luminance,max_content,max_average";

/// Inspect one securely opened regular local file without starting a decoder or audio owner.
/// The retained descriptor is the only media input; protocol access remains file/pipe only.
/// One shared five-second cancellation budget and 64 KiB output/diagnostic caps apply.
/// The existing demuxer whitelist is retained: a probe rejection leaves raw facts unknown.
///
/// # Errors
/// Returns file limits, cancellation, bounded probe, JSON and cleanup failures.
pub fn inspect_metadata(
    file: &File,
    control: &crate::PrepareCancel,
) -> Result<VideoMetadata, VideoError> {
    let entries = format!(
        "stream={STREAM_FIELDS}:stream_tags=rotate,alpha_mode,ALPHA_MODE:stream_side_data={SIDE_FIELDS}:format=format_name,duration"
    );
    let output = capture(file, control, &entries)?;
    metadata(&output)
}

fn capture(
    file: &File,
    control: &crate::PrepareCancel,
    entries: &str,
) -> Result<Vec<u8>, VideoError> {
    local_file(file)?;
    let mut command = Command::new(crate::tools::ffprobe()?);
    command.args([
        "-v",
        "error",
        "-max_alloc",
        "67108864",
        "-max_pixels",
        "8388608",
        "-threads",
        "1",
        "-probesize",
        "8388608",
        "-analyzeduration",
        "2000000",
        "-protocol_whitelist",
        "file,pipe",
    ]);
    command.args(["-format_whitelist", FORMATS]);
    command.args([
        "-select_streams",
        "v:0",
        "-show_entries",
        entries,
        "-of",
        "json",
        "-i",
        crate::ffmpeg_input::stdin_path()?,
    ]);
    process::capture_controlled(&mut command, file, control)
}

pub(crate) fn probe(file: &File, control: &crate::PrepareCancel) -> Result<VideoInfo, VideoError> {
    rgba(parse(&probe_output(file, control)?)?)
}

/// `info` for the RGBA output, which HDR sources do not have.
fn rgba(info: VideoInfo) -> Result<VideoInfo, VideoError> {
    info.rgba_filter()?;
    Ok(info)
}

pub(crate) fn probe_hardware_candidate(
    file: &File,
    control: &crate::PrepareCancel,
) -> Result<(VideoInfo, bool), VideoError> {
    let output = probe_output(file, control)?;
    let info = rgba(parse(&output)?)?;
    let raw: Value = serde_json::from_slice(&output)?;
    let eligible = hardware_candidate(&raw, &info);
    Ok((info, eligible))
}

fn probe_output(file: &File, control: &crate::PrepareCancel) -> Result<Vec<u8>, VideoError> {
    // Production requests only its original color/timing facts plus the explicit
    // geometry fields needed to validate canonical display transforms and the
    // static HDR peaks.
    capture(
        file,
        control,
        &format!(
            "stream=start_time,duration,nb_frames,codec_name,width,height,pix_fmt,sample_aspect_ratio,field_order,color_space,color_range,color_transfer,color_primaries:stream_tags=rotate,alpha_mode,ALPHA_MODE:stream_side_data={DECODE_SIDE_FIELDS}:format=format_name,duration"
        ),
    )
}

/// Side data facts of the decoding probes: display transform and static HDR peaks.
const DECODE_SIDE_FIELDS: &str = "rotation,side_data_type,displaymatrix,max_luminance,max_content";

/// What one probe admits for an explicit 4:2:0 output preference.
#[derive(Debug)]
pub(crate) struct OutputCandidate {
    pub(crate) info: VideoInfo,
    /// The stream may be decoded by VA-API at all (download or zero-copy).
    pub(crate) hardware: bool,
    /// The decoder output for this stream: 4:2:0 planes, or RGBA when ineligible.
    pub(crate) output: crate::frame::DecodeOutput,
    /// The stream is in the strict zero-copy profile of the VA-API helper.
    pub(crate) zero_copy: bool,
}

pub(crate) fn probe_output_candidate(
    file: &File,
    control: &crate::PrepareCancel,
    p010: bool,
) -> Result<OutputCandidate, VideoError> {
    // Only the explicit output opt-in requests chroma location and the codec
    // profile (zero-copy admission). Container identity is also requested for the
    // bounded VP9-alpha admission profile.
    let output = capture(
        file,
        control,
        &format!(
            "stream=start_time,duration,nb_frames,codec_name,profile,width,height,pix_fmt,sample_aspect_ratio,field_order,chroma_location,color_space,color_range,color_transfer,color_primaries:stream_tags=rotate,alpha_mode,ALPHA_MODE:stream_side_data={DECODE_SIDE_FIELDS}:format=format_name,duration"
        ),
    )?;
    let info = parse(&output)?;
    let raw: Value = serde_json::from_slice(&output)?;
    output_candidate(&raw, info, p010)
}

/// The output of an admitted stream for a 4:2:0 request. HDR has no RGBA
/// output, so HDR outside the 4:2:0 profile is refused with the condition it breaks.
fn output_candidate(
    raw: &Value,
    info: VideoInfo,
    p010: bool,
) -> Result<OutputCandidate, VideoError> {
    let hardware = hardware_candidate(raw, &info);
    let zero_copy = zero_copy_candidate(raw, &info, p010);
    let output = match (yuv420_layout(raw, &info, p010), info.yuv_color()) {
        (Ok(format), Some(color)) => crate::frame::DecodeOutput::Yuv420 { format, color },
        (Err(ineligible), Some(ResolvedYuvColor::Hdr(_))) => {
            return Err(VideoError::Unsupported(ineligible.hdr_refusal()));
        }
        _ => {
            info.rgba_filter()?;
            crate::frame::DecodeOutput::Rgba
        }
    };
    Ok(OutputCandidate {
        info,
        hardware,
        output,
        zero_copy,
    })
}

/// The condition of the 4:2:0 output a stream breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ineligible {
    /// Not 8-bit 4:2:0, or 10-bit for a consumer without P010.
    Layout,
    Alpha,
    Interlaced,
    NonSquarePixels,
    ChromaLocation,
    Rotation,
    /// RGB: no Y'CbCr colour.
    NotYuv,
    Extent,
}

impl Ineligible {
    /// The refusal of an HDR stream, which has no RGBA output to fall back to.
    fn hdr_refusal(self) -> &'static str {
        match self {
            Self::Layout | Self::NotYuv => "HDR video needs the GPU colour conversion",
            Self::Alpha => "HDR video must be opaque",
            Self::Interlaced => "HDR video must be progressive",
            Self::NonSquarePixels => "HDR video must have square pixels",
            Self::ChromaLocation => "HDR video must have left chroma location",
            Self::Rotation => "HDR video must not be rotated",
            Self::Extent => "HDR video extent outside the 4:2:0 frame budget",
        }
    }
}

/// The 4:2:0 layout the decoder emits for this stream, or `None` when it stays
/// on the RGBA path ([`yuv420_layout`]).
fn yuv420_candidate(
    raw: &Value,
    info: &VideoInfo,
    p010: bool,
) -> Option<crate::frame::Yuv420Format> {
    yuv420_layout(raw, info, p010).ok()
}

/// The 4:2:0 layout of an opaque, explicitly progressive 8- or 10-bit 4:2:0
/// Y'CbCr source with left chroma siting, square pixels and no display matrix
/// or rotation (static HDR metadata is no transform), or the first condition it
/// breaks. 10-bit sources qualify only when the consumer takes P010 (`p010`).
fn yuv420_layout(
    raw: &Value,
    info: &VideoInfo,
    p010: bool,
) -> Result<crate::frame::Yuv420Format, Ineligible> {
    let stream = &raw["streams"][0];
    let format = match stream["pix_fmt"].as_str() {
        Some("yuv420p" | "yuvj420p") => crate::frame::Yuv420Format::Nv12,
        Some("yuv420p10le" | "p010le") if p010 => crate::frame::Yuv420Format::P010,
        _ => return Err(Ineligible::Layout),
    };
    let rotated = !stream["tags"]["rotate"].is_null()
        || stream["side_data_list"].as_array().is_some_and(|side| {
            side.iter()
                .any(|item| item["side_data_type"].as_str() == Some(DISPLAY_MATRIX))
        });
    let breaks = [
        (info.alpha != VideoAlphaMode::Opaque, Ineligible::Alpha),
        (
            stream["field_order"].as_str() != Some("progressive"),
            Ineligible::Interlaced,
        ),
        (
            info.sample_aspect != crate::geometry::SampleAspect::Identity,
            Ineligible::NonSquarePixels,
        ),
        (
            stream["chroma_location"].as_str() != Some("left"),
            Ineligible::ChromaLocation,
        ),
        (rotated, Ineligible::Rotation),
        (info.yuv_color().is_none(), Ineligible::NotYuv),
        (
            format.frame_bytes(info.width, info.height).is_err(),
            Ineligible::Extent,
        ),
    ];
    match breaks.into_iter().find(|(broken, _)| *broken) {
        Some((_, ineligible)) => Err(ineligible),
        None => Ok(format),
    }
}

/// The profile of the VA-API zero-copy helper: a closed list of codec profiles
/// and bit depths whose frames VA-API exports as NV12 or P010, under the same
/// 4:2:0 conditions (and any admitted SDR color) as the software output. 10-bit
/// streams qualify only when the consumer takes P010 (`p010`). Whether the
/// driver decodes the profile is the helper's answer (`codec-unsupported`).
/// VP9 is not listed: through nvidia-vaapi-driver its inter frames differ from
/// the reference decoder, and the driver is unknown before the helper runs
/// (decision `video/vaapi-zero-copy-yuv420`).
fn zero_copy_candidate(raw: &Value, info: &VideoInfo, p010: bool) -> bool {
    use crate::frame::Yuv420Format::{Nv12, P010};
    let stream = &raw["streams"][0];
    let Some(format) = yuv420_candidate(raw, info, p010) else {
        return false;
    };
    let profile = stream["profile"].as_str();
    match stream["codec_name"].as_str() {
        Some("h264") => {
            format == Nv12 && matches!(profile, Some("High" | "Main" | "Constrained Baseline"))
        }
        Some("hevc") => matches!(
            (profile, format),
            (Some("Main"), Nv12) | (Some("Main 10"), P010)
        ),
        Some("av1") => profile == Some("Main"),
        _ => false,
    }
}

fn hardware_candidate(raw: &Value, info: &VideoInfo) -> bool {
    let stream = &raw["streams"][0];
    // Unknown field order is admitted by software, but is not proof of progressive HW input.
    info.alpha == VideoAlphaMode::Opaque
        && stream["codec_name"].as_str() == Some("h264")
        && stream["pix_fmt"].as_str() == Some("yuv420p")
        && stream["field_order"].as_str() == Some("progressive")
}

fn metadata(output: &[u8]) -> Result<VideoMetadata, VideoError> {
    if output.len() > 65536 {
        return Err(VideoError::Limit("probe output"));
    }
    let mut raw: Value = serde_json::from_slice(output)?;
    let object = raw
        .as_object_mut()
        .ok_or(VideoError::Protocol("probe object"))?;
    let streams = object
        .entry("streams")
        .or_insert_with(|| Value::Array(Vec::new()));
    let streams = streams
        .as_array_mut()
        .ok_or(VideoError::Protocol("probe streams"))?;
    if streams.len() > 1 {
        return Err(VideoError::Protocol("probe selected multiple streams"));
    }
    for stream in streams {
        let stream = stream
            .as_object_mut()
            .ok_or(VideoError::Protocol("probe stream object"))?;
        for key in STREAM_FIELDS.split(',') {
            stream.entry(key).or_insert(Value::Null);
        }
        let tags = stream.entry("tags").or_insert(serde_json::json!({}));
        let tags = tags
            .as_object_mut()
            .ok_or(VideoError::Protocol("probe tags object"))?;
        for key in ["rotate", "alpha_mode"] {
            tags.entry(key).or_insert(Value::Null);
        }
        if let Some(side_data) = stream.get_mut("side_data_list") {
            let side_data = side_data
                .as_array_mut()
                .ok_or(VideoError::Protocol("probe side data array"))?;
            for side in side_data {
                let side = side
                    .as_object_mut()
                    .ok_or(VideoError::Protocol("probe side data object"))?;
                for key in SIDE_FIELDS.split(',') {
                    side.entry(key).or_insert(Value::Null);
                }
            }
        } else {
            stream.insert("side_data_list".to_owned(), Value::Null);
        }
    }
    let format = object.entry("format").or_insert(serde_json::json!({}));
    let format = format
        .as_object_mut()
        .ok_or(VideoError::Protocol("probe format object"))?;
    for key in ["format_name", "duration"] {
        format.entry(key).or_insert(Value::Null);
    }
    Ok(VideoMetadata { raw })
}

fn token<'a>(stream: &'a Value, key: &str) -> &'a str {
    stream[key].as_str().unwrap_or("unknown")
}

fn chosen<T: ColorToken>(
    value: &str,
    default: T,
    allowed: &[T],
    assumption: &'static str,
    assumptions: &mut Vec<&'static str>,
) -> Result<T, VideoError> {
    if matches!(value, "unknown" | "unspecified" | "reserved") {
        assumptions.push(assumption);
        Ok(default)
    } else if let Some(canonical) = allowed
        .iter()
        .copied()
        .find(|candidate| candidate.token() == value)
    {
        Ok(canonical)
    } else {
        Err(VideoError::Unsupported(
            "HDR, wide gamut or unsupported source color metadata",
        ))
    }
}

/// The CPU graph of an SDR Y'CbCr source: same-depth semiplanar unpack, its
/// colour, the alpha branch, then the geometry `suffix`.
fn sdr_conversion(
    color: SdrYuvColor,
    pixel_format: &str,
    semiplanar_color: Option<&str>,
    planar_alpha_color: Option<(&str, &str)>,
    vpx_alpha: bool,
    suffix: &str,
) -> Conversion {
    let cpu = color.cpu_filter(pixel_format);
    let graph = match semiplanar_color {
        // Closed same-depth layout unpack, before any existing8bit color output.
        Some(planar) => format!("format={planar},{cpu}"),
        None => cpu,
    };
    let filter = if let Some((opaque_format, alpha_filter)) = planar_alpha_color {
        // Source A must be extracted before stripping it in the color branch.
        format!(
            "split=2[yuvacolor][yuvasourcealpha];[yuvasourcealpha]alphaextract{alpha_filter}[yuvaalpha];[yuvacolor]format={opaque_format},{graph}[yuvargb];[yuvargb][yuvaalpha]alphamerge,format=rgba"
        )
    } else if vpx_alpha {
        // Extract directly from source: inserting a format that manufactures A
        // here would turn a marker-only file into a false opaque-alpha success.
        // FFmpeg 946fcce... vf_extractplanes.c / vf_alphamerge.c.
        format!(
            "split=2[vp9color][vp9sourcealpha];[vp9sourcealpha]alphaextract[vp9alpha];[vp9color]format=yuv420p,{graph}[vp9rgb];[vp9rgb][vp9alpha]alphamerge,format=rgba"
        )
    } else {
        graph + ",lut=a=255"
    };
    Conversion::Yuv {
        color,
        filter: filter + suffix,
    }
}

fn parse(output: &[u8]) -> Result<VideoInfo, VideoError> {
    let json: Value = serde_json::from_slice(output)?;
    admit(&json)
}

fn admit(json: &Value) -> Result<VideoInfo, VideoError> {
    let stream = json["streams"]
        .as_array()
        .and_then(|v| v.first())
        .ok_or(VideoError::Unsupported("input contains no video stream"))?;
    // Preserve missing/null and explicit unknown strings as assumptions, but
    // never turn malformed typed facts into an apparently untagged SDR source.
    for key in [
        "color_space",
        "color_transfer",
        "color_primaries",
        "color_range",
    ] {
        if !stream[key].is_null() && !stream[key].is_string() {
            return Err(VideoError::Protocol(
                "probe color field must be string or null",
            ));
        }
    }
    let extent = |key: &str| {
        stream[key]
            .as_u64()
            .filter(|v| *v > 0 && *v <= 8192)
            .ok_or(VideoError::Limit("video extent"))
    };
    let width = extent("width")?;
    let height = extent("height")?;
    if width * height > MAX_PIXELS {
        return Err(VideoError::Limit("video pixel count"));
    }
    let deinterlace = Deinterlace::from_stream(stream)?;
    let mut assumptions = Vec::new();
    let pixel_format = token(stream, "pix_fmt");
    // FFmpeg946fcce libswscale/format.c:118-144,175-195: supported integerRGB inputs.
    let semiplanar_color = match pixel_format {
        "p010le" => Some("yuv420p10le"),
        "p012le" => Some("yuv420p12le"),
        _ => None,
    };
    if semiplanar_color.is_some() && token(stream, "field_order") != "progressive" {
        return Err(VideoError::Unsupported(
            "semiplanar SDR requires explicit progressive metadata",
        ));
    }
    let high_depth_rgb = matches!(
        pixel_format,
        "gbrp10le" | "gbrp12le" | "gbrp16le" | "rgb48le" | "bgr48le"
    );
    if high_depth_rgb && token(stream, "field_order") != "progressive" {
        return Err(VideoError::Unsupported(
            "high-depth RGB requires explicit progressive metadata",
        ));
    }
    if stream
        .get("tags")
        .is_some_and(|tags| !tags.is_null() && !tags.is_object())
    {
        return Err(VideoError::Protocol("stream tags must be object or null"));
    }
    let mut marker = None;
    if let Some(tags) = stream.get("tags").and_then(serde_json::Value::as_object) {
        for (key, value) in tags {
            if !key.eq_ignore_ascii_case("alpha_mode") {
                continue;
            }
            let value = match value {
                serde_json::Value::Null => continue,
                serde_json::Value::String(value) if value == "0" => false,
                serde_json::Value::String(value) if value == "1" => true,
                serde_json::Value::String(_) => {
                    return Err(VideoError::Unsupported("alpha_mode value"));
                }
                _ => return Err(VideoError::Protocol("alpha_mode must be string or null")),
            };
            if marker.is_some_and(|previous| previous != value) {
                return Err(VideoError::Protocol("contradictory alpha_mode tags"));
            }
            marker = Some(value);
        }
    }
    // Closed source-alpha mapping; never interpolate an untrusted pixel-format token.
    // FFmpeg946fcce ffv1enc.c:1961-1970 supports these8/10bit alpha formats.
    // extractplanes preserves10bit/full range; alphamerge receives explicitGRAY8.
    const ALPHA10_TO8: &str = ",scale=w=iw:h=ih:in_range=full:out_range=full:flags=bilinear+accurate_rnd+bitexact,format=gray";
    let planar_alpha_color = match pixel_format {
        "yuva420p" => Some(("yuv420p", "")),
        "yuva422p" => Some(("yuv422p", "")),
        "yuva444p" => Some(("yuv444p", "")),
        "yuva420p10le" => Some(("yuv420p10le", ALPHA10_TO8)),
        "yuva422p10le" => Some(("yuv422p10le", ALPHA10_TO8)),
        "yuva444p10le" => Some(("yuv444p10le", ALPHA10_TO8)),
        _ => None,
    };
    let vpx_alpha = marker == Some(true) && matches!(token(stream, "codec_name"), "vp8" | "vp9");
    let alpha = if vpx_alpha {
        VideoAlphaMode::Straight
    } else if planar_alpha_color.is_some() {
        if token(stream, "codec_name") != "ffv1" {
            return Err(VideoError::Unsupported("planar alpha codec not validated"));
        }
        if marker == Some(false) {
            return Err(VideoError::Unsupported(
                "alpha format contradicts alpha_mode0",
            ));
        }
        VideoAlphaMode::Straight
    } else if matches!(pixel_format, "rgba" | "bgra" | "argb" | "abgr") {
        if !matches!(token(stream, "codec_name"), "ffv1" | "qtrle") {
            return Err(VideoError::Unsupported("packed alpha codec not validated"));
        }
        if marker == Some(false) {
            return Err(VideoError::Unsupported(
                "alpha format contradicts alpha_mode0",
            ));
        }
        VideoAlphaMode::Straight
    } else {
        if marker == Some(true) {
            return Err(VideoError::Unsupported(
                "alpha marker without supported packed alpha decoder",
            ));
        }
        VideoAlphaMode::Opaque
    };
    let geometry = crate::geometry::geometry(stream, width, height, alpha)?;
    if planar_alpha_color.is_some()
        && (token(stream, "field_order") != "progressive"
            || width % 2 != 0
            || height % 2 != 0
            || geometry.sample_aspect != crate::geometry::SampleAspect::Identity
            || !geometry.suffix.is_empty())
    {
        return Err(VideoError::Unsupported(
            "planar alpha requires progressive even identity geometry",
        ));
    }
    if vpx_alpha {
        // First proven profile: actual alpha is still required by alphaextract at runtime.
        let container = json["format"]["format_name"].as_str().unwrap_or("");
        let geometry_allowed = if token(stream, "codec_name") == "vp9" {
            geometry.explicit_sample_aspect && !geometry.has_rotation
        } else {
            token(stream, "sample_aspect_ratio") == "1:1" && geometry.suffix.is_empty()
        };
        if pixel_format != "yuv420p"
            || width % 2 != 0
            || height % 2 != 0
            || token(stream, "field_order") != "progressive"
            || !geometry_allowed
            || !container
                .split(',')
                .any(|name| matches!(name, "matroska" | "webm"))
        {
            return Err(VideoError::Unsupported(
                "VPx alpha requires progressive 8-bit 420 and validated codec-specific geometry in WebM/Matroska",
            ));
        }
    }
    // FFmpeg 946fcce07b6dcd0331c8cc609192aeff5e1924f8 vf_bwdif.c:132-168
    // admits these planar10/12 formats with the same per-plane geometry limits.
    if deinterlace != Deinterlace::Progressive {
        if !matches!(
            pixel_format,
            "yuv420p"
                | "yuv422p"
                | "yuv444p"
                | "yuvj420p"
                | "yuvj422p"
                | "yuvj444p"
                | "yuv420p10le"
                | "yuv422p10le"
                | "yuv444p10le"
                | "yuv420p12le"
                | "yuv422p12le"
                | "yuv444p12le"
        ) {
            return Err(VideoError::Unsupported(
                "deinterlace requires planar 8/10/12-bit SDR YUV",
            ));
        }
        // bwdif requires at least three columns in every plane, including
        // half-width chroma; even 4:2:x therefore needs at least six luma columns.
        let subsampled_width = matches!(
            pixel_format,
            "yuv420p"
                | "yuv422p"
                | "yuvj420p"
                | "yuvj422p"
                | "yuv420p10le"
                | "yuv422p10le"
                | "yuv420p12le"
                | "yuv422p12le"
        );
        if width < if subsampled_width { 6 } else { 4 }
            || height < 8
            || height % 2 != 0
            || (matches!(
                pixel_format,
                "yuv420p" | "yuvj420p" | "yuv420p10le" | "yuv420p12le"
            ) && height % 4 != 0)
        {
            return Err(VideoError::Unsupported("deinterlace field plane extent"));
        }
    }
    let conversion = match pixel_format {
        "rgb24" | "bgr24" | "bgr0" | "rgb0" | "bgra" | "rgba" | "argb" | "abgr" | "gbrp"
        | "gbrp10le" | "gbrp12le" | "gbrp16le" | "rgb48le" | "bgr48le" => {
            chosen(
                token(stream, "color_range"),
                "pc",
                &["pc"],
                "untagged RGB range assumed full",
                &mut assumptions,
            )?;
            chosen(
                token(stream, "color_space"),
                "gbr",
                &["gbr", "rgb"],
                "untagged RGB matrix assumed identity",
                &mut assumptions,
            )?;
            chosen(
                token(stream, "color_transfer"),
                "iec61966-2-1",
                &["iec61966-2-1"],
                "untagged RGB transfer assumed sRGB",
                &mut assumptions,
            )?;
            chosen(
                token(stream, "color_primaries"),
                "bt709",
                &["bt709"],
                "untagged RGB primaries assumed BT.709/sRGB",
                &mut assumptions,
            )?;
            let filter = if high_depth_rgb {
                "scale=w=iw:h=ih:in_range=full:out_range=full:flags=bilinear+accurate_rnd+bitexact,format=rgba,lut=a=255".to_owned()
            } else {
                match alpha {
                    VideoAlphaMode::Opaque => "format=rgba,lut=a=255",
                    VideoAlphaMode::Straight => "format=rgba",
                }
                .to_owned()
            };
            Conversion::Rgb {
                filter: filter + &geometry.suffix,
            }
        }
        "yuv420p" | "yuv422p" | "yuv444p" | "yuvj420p" | "yuvj422p" | "yuvj444p" | "nv12"
        | "yuv420p10le" | "yuv422p10le" | "yuv444p10le" | "yuv420p12le" | "yuv422p12le"
        | "yuv444p12le" | "yuva420p" | "yuva422p" | "yuva444p" | "yuva420p10le"
        | "yuva422p10le" | "yuva444p10le" | "p010le" | "p012le" => {
            if width % 2 != 0 || height % 2 != 0 {
                return Err(VideoError::Unsupported("odd YUV extent for SDR conversion"));
            }
            let resolved =
                ResolvedYuvColor::resolve(stream, height, pixel_format, &mut assumptions)?;
            match resolved {
                ResolvedYuvColor::Hdr(color) => Conversion::Hdr { color },
                ResolvedYuvColor::Sdr(color) => sdr_conversion(
                    color,
                    pixel_format,
                    semiplanar_color,
                    planar_alpha_color,
                    vpx_alpha,
                    &geometry.suffix,
                ),
            }
        }
        _ => {
            return Err(VideoError::Unsupported(
                "video pixel format (bounded planar SDR or packed RGB profile)",
            ));
        }
    };
    let duration = json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v < 7.0 * 24.0 * 3600.0)
        .map(Duration::from_secs_f64);
    Ok(VideoInfo {
        alpha,
        sample_aspect: geometry.sample_aspect,
        width: geometry.width,
        height: geometry.height,
        codec: token(stream, "codec_name").to_owned(),
        duration,
        source_start_ns: stream["start_time"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && v.abs() < 604800.)
            .map(|v| (v * 1e9).round() as i64),
        stream_duration: stream["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0. && *v < 604800.)
            .map(Duration::from_secs_f64),
        color_assumptions: assumptions,
        conversion,
        deinterlace,
        packets: stream["nb_frames"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0),
    })
}

#[cfg(test)]
mod tests {
    const OLD_HD_FILTER: &str = "colorspace=ispace=bt709:itrc=bt709:iprimaries=bt709:irange=tv:all=bt709:trc=bt709:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255";

    fn nv12_hd_facts() -> Value {
        serde_json::json!({"streams":[{"codec_name":"h264","profile":"High","width":64,"height":578,"pix_fmt":"yuv420p","field_order":"progressive","sample_aspect_ratio":"1:1","chroma_location":"left","color_space":null,"color_transfer":null,"color_primaries":null,"color_range":null}]})
    }

    #[test]
    fn nv12_resolved_defaults_preserve_old_cpu_graph_and_raw_facts() {
        let assumptions = vec![
            "untagged HD matrix assumed BT.709",
            "untagged YUV transfer assumed BT.709/BT.601 SDR",
            "untagged YUV primaries assumed BT.709/BT.601 by height",
            "untagged YUV range assumed limited (full for yuvj)",
        ];
        let keys = [
            "color_space",
            "color_transfer",
            "color_primaries",
            "color_range",
        ];
        for missing in [
            Value::Null,
            serde_json::json!("unknown"),
            serde_json::json!("unspecified"),
            serde_json::json!("reserved"),
        ] {
            let mut raw = nv12_hd_facts();
            for key in keys {
                raw["streams"][0][key] = missing.clone();
            }
            let before = raw.clone();
            let info = admit(&raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!(info.rgba_filter().unwrap(), OLD_HD_FILTER);
            assert_eq!(info.color_assumptions, assumptions);
            assert!(zero_copy_candidate(&raw, &info, true));
        }
        let mut raw = nv12_hd_facts();
        for key in keys {
            raw["streams"][0].as_object_mut().unwrap().remove(key);
        }
        let info = admit(&raw).unwrap();
        assert_eq!(info.rgba_filter().unwrap(), OLD_HD_FILTER);
        assert!(zero_copy_candidate(&raw, &info, true));
        for (key, value) in [
            ("color_space", "bt709"),
            ("color_transfer", "bt709"),
            ("color_primaries", "bt709"),
            ("color_range", "tv"),
        ] {
            raw["streams"][0][key] = value.into();
        }
        let info = admit(&raw).unwrap();
        assert_eq!(info.rgba_filter().unwrap(), OLD_HD_FILTER);
        assert!(info.color_assumptions.is_empty());
        assert!(zero_copy_candidate(&raw, &info, true));
        let mut sd = nv12_hd_facts();
        sd["streams"][0]["height"] = 576.into();
        let info = admit(&sd).unwrap();
        assert!(info.rgba_filter().unwrap().starts_with(
            "colorspace=ispace=smpte170m:itrc=smpte170m:iprimaries=smpte170m:irange=tv:"
        ));
        // The renderer converts any admitted SDR colour, so BT.601 stays zero-copy.
        assert!(zero_copy_candidate(&sd, &info, true));
    }

    #[test]
    fn nv12_effective_identity_sar_preserves_cpu_geometry_and_raw_facts() {
        let baseline = admit(&nv12_hd_facts()).unwrap();
        for sar in [
            Value::Null,
            serde_json::json!("unknown"),
            serde_json::json!("0:1"),
            serde_json::json!("1:1"),
            serde_json::json!("2:2"),
        ] {
            let mut raw = nv12_hd_facts();
            raw["streams"][0]["sample_aspect_ratio"] = sar;
            let before = raw.clone();
            let info = admit(&raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!(info.rgba_filter().unwrap(), baseline.rgba_filter().unwrap());
            assert_eq!((info.width, info.height), (baseline.width, baseline.height));
            assert_eq!(info.color_assumptions, baseline.color_assumptions);
            assert!(zero_copy_candidate(&raw, &info, true));
        }
        let mut raw = nv12_hd_facts();
        raw["streams"][0]
            .as_object_mut()
            .unwrap()
            .remove("sample_aspect_ratio");
        let before = raw.clone();
        let info = admit(&raw).unwrap();
        assert_eq!(raw, before);
        assert_eq!(info.rgba_filter().unwrap(), OLD_HD_FILTER);
        assert!(zero_copy_candidate(&raw, &info, true));
    }

    #[test]
    fn nv12_nonidentity_sar_is_not_inferred_from_rounded_extent() {
        let mut raw = nv12_hd_facts();
        raw["streams"][0]["width"] = 8.into();
        for (sar, width, suffix) in [
            ("100:101", 8, ",scale=w=8:h=578:flags=bicubic,setsar=1"),
            ("2:1", 16, ",scale=w=16:h=578:flags=bicubic,setsar=1"),
        ] {
            raw["streams"][0]["sample_aspect_ratio"] = sar.into();
            let before = raw.clone();
            let info = admit(&raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!((info.width, info.height), (width, 578));
            assert_eq!(
                info.rgba_filter().unwrap(),
                format!("{OLD_HD_FILTER}{suffix}")
            );
            assert!(!zero_copy_candidate(&raw, &info, true));
        }
        for invalid in [
            serde_json::json!(false),
            serde_json::json!(2),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!("0:2"),
            serde_json::json!("1:0"),
            serde_json::json!("65536:1"),
            serde_json::json!("1"),
            serde_json::json!("1:2:3"),
        ] {
            raw["streams"][0]["sample_aspect_ratio"] = invalid;
            assert!(admit(&raw).is_err());
        }
    }

    #[test]
    fn nv12_resolved_defaults_keep_noncolor_guards_and_color_refusals() {
        for (key, value) in [
            ("chroma_location", Value::Null),
            ("chroma_location", serde_json::json!("center")),
            ("field_order", serde_json::json!("unknown")),
            ("field_order", serde_json::json!("tt")),
            ("pix_fmt", serde_json::json!("yuv420p10le")),
            ("pix_fmt", serde_json::json!("bgra")),
            ("side_data_list", serde_json::json!([{"rotation":180}])),
            ("tags", serde_json::json!({"rotate":"90"})),
        ] {
            let mut raw = nv12_hd_facts();
            raw["streams"][0][key] = value;
            if let Ok(info) = admit(&raw) {
                assert!(!zero_copy_candidate(&raw, &info, true), "{key}");
            }
        }
        // Admitted SDR colours other than BT.709 limited keep the zero-copy path.
        for (key, value) in [
            ("color_space", "smpte170m"),
            ("color_transfer", "iec61966-2-1"),
            ("color_primaries", "smpte170m"),
            ("color_range", "pc"),
        ] {
            let mut raw = nv12_hd_facts();
            raw["streams"][0][key] = value.into();
            let info = admit(&raw).unwrap();
            assert!(zero_copy_candidate(&raw, &info, true), "{key}={value}");
        }
        for key in [
            "color_space",
            "color_transfer",
            "color_primaries",
            "color_range",
        ] {
            for value in [
                serde_json::json!(12),
                serde_json::json!({}),
                serde_json::json!([]),
                serde_json::json!(false),
            ] {
                let mut raw = nv12_hd_facts();
                raw["streams"][0][key] = value;
                assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))), "{key}");
            }
        }
        for (key, value) in [
            ("color_space", "bt2020nc"),
            ("color_transfer", "smpte2084"),
            ("color_transfer", "arib-std-b67"),
            ("color_primaries", "bt2020"),
        ] {
            let mut raw = nv12_hd_facts();
            raw["streams"][0][key] = value.into();
            assert!(matches!(admit(&raw), Err(VideoError::Unsupported(_))));
        }
    }

    use super::*;

    fn main10_bt2020_facts() -> Value {
        serde_json::json!({"streams":[{"codec_name":"hevc","profile":"Main 10","width":64,"height":64,"pix_fmt":"yuv420p10le","field_order":"progressive","sample_aspect_ratio":"1:1","chroma_location":"left","color_space":"bt2020nc","color_transfer":"bt2020-10","color_primaries":"bt2020","color_range":"tv"}]})
    }

    const BT2020_LIMITED_10: ResolvedYuvColor = ResolvedYuvColor::Sdr(SdrYuvColor {
        matrix: YuvMatrix::Bt2020Ncl,
        transfer: YuvTransfer::Bt2020_10,
        primaries: YuvPrimaries::Bt2020,
        range: YuvRange::Limited,
    });

    #[test]
    fn bt2020_sdr_10bit_is_admitted_with_typed_color_and_one_cpu_graph() {
        let raw = main10_bt2020_facts();
        let info = admit(&raw).unwrap();
        assert_eq!(info.yuv_color(), Some(BT2020_LIMITED_10));
        assert!(info.color_assumptions.is_empty());
        assert_eq!(
            info.rgba_filter().unwrap(),
            "colorspace=ispace=bt2020nc:itrc=bt2020-10:iprimaries=bt2020:irange=tv:all=bt709:trc=bt2020-10:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255"
        );
        assert_eq!(
            yuv420_candidate(&raw, &info, true),
            Some(crate::frame::Yuv420Format::P010)
        );
        assert_eq!(yuv420_candidate(&raw, &info, false), None);
        // HEVC Main 10 in BT.2020 SDR is zero-copy P010, but only for a P010 consumer.
        assert!(zero_copy_candidate(&raw, &info, true));
        assert!(!zero_copy_candidate(&raw, &info, false));

        let mut semiplanar = raw.clone();
        semiplanar["streams"][0]["pix_fmt"] = "p010le".into();
        semiplanar["streams"][0]["color_transfer"] = "bt2020-12".into();
        semiplanar["streams"][0]["color_range"] = "pc".into();
        let info = admit(&semiplanar).unwrap();
        assert_eq!(
            info.yuv_color(),
            Some(ResolvedYuvColor::Sdr(SdrYuvColor {
                matrix: YuvMatrix::Bt2020Ncl,
                transfer: YuvTransfer::Bt2020_12,
                primaries: YuvPrimaries::Bt2020,
                range: YuvRange::Full,
            }))
        );
        assert!(info.rgba_filter().unwrap().starts_with(
            "format=yuv420p10le,colorspace=ispace=bt2020nc:itrc=bt2020-12:iprimaries=bt2020:irange=pc:"
        ));
        assert_eq!(
            yuv420_candidate(&semiplanar, &info, true),
            Some(crate::frame::Yuv420Format::P010)
        );
    }

    #[test]
    fn bt2020_unpaired_matrix_or_primaries_and_other_metadata_are_refused() {
        for (key, value) in [
            ("color_primaries", Value::Null),
            ("color_primaries", serde_json::json!("bt709")),
            ("color_space", Value::Null),
            ("color_space", serde_json::json!("bt709")),
        ] {
            let mut raw = main10_bt2020_facts();
            raw["streams"][0][key] = value;
            assert!(
                matches!(
                    admit(&raw),
                    Err(VideoError::Unsupported(
                        "BT.2020 matrix and primaries must be tagged together"
                    ))
                ),
                "{key}"
            );
        }
        for (key, value) in [
            ("color_space", "bt2020c"),
            ("color_transfer", "smpte428"),
            ("color_primaries", "smpte432"),
        ] {
            let mut raw = main10_bt2020_facts();
            raw["streams"][0][key] = value.into();
            assert!(
                matches!(
                    admit(&raw),
                    Err(VideoError::Unsupported(
                        "HDR, wide gamut or unsupported source color metadata"
                    ))
                ),
                "{key}={value}"
            );
        }
    }

    fn pq_facts(side: Value) -> Value {
        let mut raw = main10_bt2020_facts();
        raw["streams"][0]["color_transfer"] = "smpte2084".into();
        raw["streams"][0]["side_data_list"] = side;
        raw
    }

    const HDR_NEEDS_GPU: &str = "HDR video needs the GPU colour conversion";

    #[test]
    fn pq_and_hlg_are_admitted_only_for_the_p010_output() {
        let raw = pq_facts(serde_json::json!([
            {"side_data_type":"Content light level metadata","max_content":4000,"max_average":400},
            {"side_data_type":"Mastering display metadata","max_luminance":"1000/1","min_luminance":"1/200"},
        ]));
        let info = admit(&raw).unwrap();
        let pq = ResolvedYuvColor::Hdr(HdrYuvColor::Pq {
            range: YuvRange::Limited,
            source_peak: 4000,
        });
        assert_eq!(info.yuv_color(), Some(pq));
        assert!(info.color_assumptions.is_empty());
        // No CPU graph: the RGBA output refuses with the reason, not a silent SDR picture.
        assert!(matches!(
            info.rgba_filter(),
            Err(VideoError::Unsupported(HDR_NEEDS_GPU))
        ));
        assert!(matches!(
            rgba(admit(&raw).unwrap()),
            Err(VideoError::Unsupported(HDR_NEEDS_GPU))
        ));
        let candidate = output_candidate(&raw, admit(&raw).unwrap(), true).unwrap();
        assert_eq!(
            candidate.output,
            crate::frame::DecodeOutput::Yuv420 {
                format: crate::frame::Yuv420Format::P010,
                color: pq
            }
        );
        // HEVC Main 10 PQ takes the existing zero-copy P010 path.
        assert!(candidate.zero_copy);
        assert!(matches!(
            output_candidate(&raw, admit(&raw).unwrap(), false),
            Err(VideoError::Unsupported(HDR_NEEDS_GPU))
        ));
        // Outside the 4:2:0 profile HDR has no fallback: the refusal names the condition.
        for (key, value, reason) in [
            (
                "tags",
                serde_json::json!({"rotate":"90"}),
                "HDR video must not be rotated",
            ),
            (
                "sample_aspect_ratio",
                serde_json::json!("4:3"),
                "HDR video must have square pixels",
            ),
            (
                "chroma_location",
                serde_json::json!("topleft"),
                "HDR video must have left chroma location",
            ),
        ] {
            let mut odd = raw.clone();
            odd["streams"][0][key] = value;
            assert!(
                matches!(
                    output_candidate(&odd, admit(&odd).unwrap(), true),
                    Err(VideoError::Unsupported(actual)) if actual == reason
                ),
                "{key}"
            );
        }

        // Odd 4:2:0 extents are refused at admission, before any output choice.
        let mut odd = raw.clone();
        odd["streams"][0]["width"] = serde_json::json!(1919);
        assert!(matches!(admit(&odd), Err(VideoError::Unsupported(_))));

        let mut hlg = main10_bt2020_facts();
        hlg["streams"][0]["color_transfer"] = "arib-std-b67".into();
        hlg["streams"][0]["color_range"] = "pc".into();
        hlg["streams"][0]["pix_fmt"] = "p010le".into();
        let info = admit(&hlg).unwrap();
        let color = ResolvedYuvColor::Hdr(HdrYuvColor::Hlg {
            range: YuvRange::Full,
        });
        assert_eq!(info.yuv_color(), Some(color));
        assert!(info.rgba_filter().is_err());
        assert_eq!(
            output_candidate(&hlg, info, true).unwrap().output,
            crate::frame::DecodeOutput::Yuv420 {
                format: crate::frame::Yuv420Format::P010,
                color
            }
        );
    }

    #[test]
    fn pq_peak_is_maxcll_then_mastering_then_1000_within_100_to_10000() {
        let content = |value: Value| serde_json::json!({"side_data_type":"Content light level metadata","max_content":value});
        let mastering = |value: &str| serde_json::json!({"side_data_type":"Mastering display metadata","max_luminance":value});
        for (side, peak) in [
            (serde_json::json!(null), 1000),
            (serde_json::json!([]), 1000),
            (serde_json::json!([content(1000.into())]), 1000),
            (
                serde_json::json!([content(0.into()), mastering("4000/1")]),
                4000,
            ),
            (
                serde_json::json!([mastering("40000000/10000"), content(Value::Null)]),
                4000,
            ),
            (serde_json::json!([mastering("10005/10")]), 1001),
            (serde_json::json!([mastering("0/1")]), 1000),
            (serde_json::json!([content(50.into())]), 100),
            (serde_json::json!([content(65535.into())]), 10000),
            (
                serde_json::json!([mastering("20000/1"), content(600.into())]),
                600,
            ),
        ] {
            let info = admit(&pq_facts(side.clone())).unwrap();
            assert_eq!(
                info.yuv_color(),
                Some(ResolvedYuvColor::Hdr(HdrYuvColor::Pq {
                    range: YuvRange::Limited,
                    source_peak: peak
                })),
                "{side}"
            );
        }
        for side in [
            serde_json::json!([content("1000".into())]),
            serde_json::json!([content((-1).into())]),
            serde_json::json!([mastering("1000")]),
            serde_json::json!([mastering("1000/0")]),
            serde_json::json!([{"side_data_type":"Mastering display metadata","max_luminance":1000}]),
        ] {
            assert!(
                matches!(admit(&pq_facts(side.clone())), Err(VideoError::Protocol(_))),
                "{side}"
            );
        }
        // Other side data remains a refusal.
        assert!(matches!(
            admit(&pq_facts(
                serde_json::json!([{"side_data_type":"Spherical Mapping"}])
            )),
            Err(VideoError::Unsupported(
                "video display transform or side data"
            ))
        ));
    }

    #[test]
    fn hdr_needs_the_bt2020_pair_and_progressive_10bit_420() {
        for transfer in ["smpte2084", "arib-std-b67"] {
            let hdr = |key: &str, value: Value| {
                let mut raw = main10_bt2020_facts();
                raw["streams"][0]["color_transfer"] = transfer.into();
                raw["streams"][0][key] = value;
                admit(&raw)
            };
            let mut bt709 = main10_bt2020_facts();
            bt709["streams"][0]["color_transfer"] = transfer.into();
            bt709["streams"][0]["color_space"] = "bt709".into();
            bt709["streams"][0]["color_primaries"] = "bt709".into();
            assert!(
                matches!(
                    admit(&bt709),
                    Err(VideoError::Unsupported(
                        "HDR transfer requires the BT.2020 NCL matrix and BT.2020 primaries"
                    ))
                ),
                "{transfer}"
            );
            for (key, value) in [("color_space", "bt709"), ("color_primaries", "bt709")] {
                assert!(
                    matches!(
                        hdr(key, value.into()),
                        Err(VideoError::Unsupported(
                            "BT.2020 matrix and primaries must be tagged together"
                        ))
                    ),
                    "{transfer} {key}={value}"
                );
            }
            for (key, value) in [
                ("pix_fmt", serde_json::json!("yuv420p")),
                ("pix_fmt", serde_json::json!("yuv420p12le")),
                ("pix_fmt", serde_json::json!("yuv422p10le")),
                ("pix_fmt", serde_json::json!("yuv444p10le")),
                ("field_order", serde_json::json!("tt")),
                ("field_order", serde_json::json!("unknown")),
                ("field_order", Value::Null),
            ] {
                assert!(
                    matches!(
                        hdr(key, value.clone()),
                        Err(VideoError::Unsupported(
                            "HDR video must be progressive 10-bit 4:2:0"
                        ))
                    ),
                    "{transfer} {key}={value}"
                );
            }
        }
    }

    #[test]
    fn yuv420_candidate_takes_any_admitted_sdr_420_and_refuses_12bit_422_interlaced() {
        let mut vp9 = main10_bt2020_facts();
        for (key, value) in [
            ("codec_name", "vp9"),
            ("pix_fmt", "yuv420p"),
            ("color_space", "smpte170m"),
            ("color_transfer", "smpte170m"),
            ("color_primaries", "bt470bg"),
            ("color_range", "pc"),
        ] {
            vp9["streams"][0][key] = value.into();
        }
        let info = admit(&vp9).unwrap();
        assert_eq!(
            info.yuv_color(),
            Some(ResolvedYuvColor::Sdr(SdrYuvColor {
                matrix: YuvMatrix::Smpte170m,
                transfer: YuvTransfer::Smpte170m,
                primaries: YuvPrimaries::Bt470bg,
                range: YuvRange::Full,
            }))
        );
        for p010 in [false, true] {
            assert_eq!(
                yuv420_candidate(&vp9, &info, p010),
                Some(crate::frame::Yuv420Format::Nv12)
            );
        }
        assert!(!hardware_candidate(&vp9, &info));
        assert!(!zero_copy_candidate(&vp9, &info, true));

        let mut full = vp9.clone();
        full["streams"][0]["pix_fmt"] = "yuvj420p".into();
        full["streams"][0]["color_range"] = Value::Null;
        let info = admit(&full).unwrap();
        assert!(matches!(
            info.yuv_color(),
            Some(ResolvedYuvColor::Sdr(SdrYuvColor {
                range: YuvRange::Full,
                ..
            }))
        ));
        assert_eq!(
            yuv420_candidate(&full, &info, false),
            Some(crate::frame::Yuv420Format::Nv12)
        );

        for (key, value) in [
            ("pix_fmt", "yuv420p12le"),
            ("pix_fmt", "p012le"),
            ("pix_fmt", "yuv422p10le"),
            ("pix_fmt", "yuv422p"),
            ("pix_fmt", "yuv444p10le"),
            ("field_order", "tt"),
            ("field_order", "unknown"),
            ("chroma_location", "center"),
        ] {
            let mut raw = main10_bt2020_facts();
            raw["streams"][0][key] = value.into();
            let info = admit(&raw).unwrap();
            assert_eq!(yuv420_candidate(&raw, &info, true), None, "{key}={value}");
        }
    }

    fn vp9_alpha_facts() -> Value {
        serde_json::json!({"format":{"format_name":"matroska,webm"},"streams":[{
            "width":64,"height":64,"codec_name":"vp9","pix_fmt":"yuv420p",
            "field_order":"progressive","sample_aspect_ratio":"1:1",
            "color_space":"bt709","color_transfer":"iec61966-2-1",
            "color_primaries":"bt709","color_range":"tv","tags":{"alpha_mode":"1"}}]})
    }

    #[test]
    fn yuva10_alpha_ffv1_extracts_fullrange_before_explicit_gray8_merge() {
        for (pixel, opaque) in [
            ("yuva420p10le", "yuv420p10le"),
            ("yuva422p10le", "yuv422p10le"),
            ("yuva444p10le", "yuv444p10le"),
        ] {
            for marker in [None, Some(serde_json::json!("1"))] {
                let mut raw = yuva_alpha_facts(pixel);
                if let Some(value) = marker {
                    raw["streams"][0]["tags"] = serde_json::json!({"alpha_mode":value});
                }
                let info = admit(&raw).unwrap();
                assert_eq!(info.alpha, VideoAlphaMode::Straight);
                assert_eq!(
                    info.rgba_filter().unwrap(),
                    format!(
                        "split=2[yuvacolor][yuvasourcealpha];[yuvasourcealpha]alphaextract,scale=w=iw:h=ih:in_range=full:out_range=full:flags=bilinear+accurate_rnd+bitexact,format=gray[yuvaalpha];[yuvacolor]format={opaque},colorspace=ispace=bt709:itrc=bt709:iprimaries=bt709:irange=tv:all=bt709:trc=bt709:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba[yuvargb];[yuvargb][yuvaalpha]alphamerge,format=rgba"
                    )
                );
                assert_eq!(info.libvpx_alpha_decoder(), None);
                assert_eq!(info.encoder_time_base(), "demux");
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
        }
    }

    #[test]
    fn yuva10_alpha_refuses_unproven_depth_codec_geometry_and_metadata() {
        let base = yuva_alpha_facts("yuva420p10le");
        for (key, value) in [
            ("codec_name", serde_json::json!("qtrle")),
            ("codec_name", serde_json::json!("vp9")),
            ("pix_fmt", serde_json::json!("yuva420p12le")),
            ("pix_fmt", serde_json::json!("yuva444p10be")),
            ("field_order", Value::Null),
            ("field_order", serde_json::json!("tt")),
            ("sample_aspect_ratio", serde_json::json!("100:101")),
            ("sample_aspect_ratio", serde_json::json!("2:1")),
            ("width", serde_json::json!(63)),
            ("height", serde_json::json!(7)),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("tags", serde_json::json!({"alpha_mode":"0"})),
            ("tags", serde_json::json!({"rotate":"90"})),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        for marker in [
            serde_json::json!(10),
            serde_json::json!(true),
            serde_json::json!([]),
        ] {
            let mut raw = base.clone();
            raw["streams"][0]["tags"] = serde_json::json!({"alpha_mode":marker});
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))));
        }
    }

    fn yuva_alpha_facts(pixel: &str) -> Value {
        serde_json::json!({"streams":[{"width":64,"height":8,"codec_name":"ffv1","pix_fmt":pixel,"field_order":"progressive","sample_aspect_ratio":"1:1","color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv"}]})
    }

    #[test]
    fn yuva_alpha_ffv1_preserves_source_alpha_and_exact_color_branch() {
        for (pixel, opaque) in [
            ("yuva420p", "yuv420p"),
            ("yuva422p", "yuv422p"),
            ("yuva444p", "yuv444p"),
        ] {
            for marker in [None, Some(Value::Null), Some(serde_json::json!("1"))] {
                let mut raw = yuva_alpha_facts(pixel);
                if let Some(value) = marker {
                    raw["streams"][0]["tags"] = serde_json::json!({"alpha_mode":value});
                }
                let info = admit(&raw).unwrap();
                assert_eq!(info.alpha, VideoAlphaMode::Straight);
                assert_eq!(
                    info.rgba_filter().unwrap(),
                    format!(
                        "split=2[yuvacolor][yuvasourcealpha];[yuvasourcealpha]alphaextract[yuvaalpha];[yuvacolor]format={opaque},colorspace=ispace=bt709:itrc=bt709:iprimaries=bt709:irange=tv:all=bt709:trc=bt709:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba[yuvargb];[yuvargb][yuvaalpha]alphamerge,format=rgba"
                    )
                );
                assert_eq!(info.libvpx_alpha_decoder(), None);
                let mut command = Command::new("/usr/bin/ffmpeg");
                info.configure_input_decoder(&mut command);
                assert_eq!(command.get_args().count(), 0);
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
            let info = admit(&yuva_alpha_facts(opaque)).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Opaque);
            assert_eq!(info.rgba_filter().unwrap(), OLD_HD_FILTER);
        }
    }

    #[test]
    fn yuva_alpha_refuses_codec_marker_depth_hdr_and_geometry_mismatch() {
        let base = yuva_alpha_facts("yuva420p");
        for (key, value) in [
            ("codec_name", serde_json::json!("qtrle")),
            ("codec_name", serde_json::json!("vp9")),
            ("pix_fmt", serde_json::json!("yuva420p12le")),
            ("pix_fmt", serde_json::json!("yuva444p16be")),
            ("field_order", Value::Null),
            ("field_order", serde_json::json!("unknown")),
            ("field_order", serde_json::json!("tt")),
            ("sample_aspect_ratio", serde_json::json!("100:101")),
            ("sample_aspect_ratio", serde_json::json!("2:1")),
            ("width", serde_json::json!(63)),
            ("height", serde_json::json!(7)),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("tags", serde_json::json!({"alpha_mode":"0"})),
            ("tags", serde_json::json!({"rotate":"90"})),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        for marker in [
            serde_json::json!(1),
            serde_json::json!(true),
            serde_json::json!({}),
        ] {
            let mut raw = base.clone();
            raw["streams"][0]["tags"] = serde_json::json!({"alpha_mode":marker});
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))));
        }
        let mut conflicting = base;
        conflicting["streams"][0]["tags"] = serde_json::json!({"alpha_mode":"1","ALPHA_MODE":"0"});
        assert!(matches!(admit(&conflicting), Err(VideoError::Protocol(_))));
    }

    #[test]
    fn vp8_alpha_retains_source_alpha_and_selects_libvpx() {
        for key in ["alpha_mode", "ALPHA_MODE", "Alpha_Mode"] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0]["codec_name"] = "vp8".into();
            raw["streams"][0]["tags"] = serde_json::json!({(key):"1"});
            let info = admit(&raw).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            let vp9 = admit(&vp9_alpha_facts()).unwrap();
            assert_eq!(info.rgba_filter().unwrap(), vp9.rgba_filter().unwrap()); // Exact proven VP9 graph unchanged.
            assert!(
                info.rgba_filter()
                    .unwrap()
                    .starts_with("split=2[vp9color][vp9sourcealpha];[vp9sourcealpha]alphaextract")
            );
            assert!(!info.rgba_filter().unwrap().contains("lut=a=255"));
            let mut command = Command::new("/usr/bin/ffmpeg");
            info.configure_input_decoder(&mut command);
            command.args(["-i", crate::ffmpeg_input::stdin_path().unwrap()]);
            assert_eq!(
                command
                    .get_args()
                    .map(|arg| arg.to_str().unwrap())
                    .collect::<Vec<_>>(),
                vec![
                    "-c:v",
                    "libvpx",
                    "-i",
                    crate::ffmpeg_input::stdin_path().unwrap()
                ]
            );
            assert!(!hardware_candidate(&raw, &info));
            assert!(!zero_copy_candidate(&raw, &info, true));
            raw["streams"][0]["tags"] = serde_json::json!({"alpha_mode":"0"});
            let opaque = admit(&raw).unwrap();
            assert_eq!(opaque.alpha, VideoAlphaMode::Opaque);
            assert_eq!(opaque.libvpx_alpha_decoder(), None);
            assert_eq!(
                opaque.rgba_filter().unwrap(),
                "colorspace=ispace=bt709:itrc=iec61966-2-1:iprimaries=bt709:irange=tv:all=bt709:trc=iec61966-2-1:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255"
            );
        }
    }

    #[test]
    fn vp8_alpha_refuses_unproven_profiles_and_malformed_markers() {
        let mut base = vp9_alpha_facts();
        base["streams"][0]["codec_name"] = "vp8".into();
        for (key, value) in [
            ("pix_fmt", serde_json::json!("yuva420p")),
            ("pix_fmt", serde_json::json!("yuv420p10le")),
            ("field_order", serde_json::json!("unknown")),
            ("field_order", serde_json::json!("tt")),
            ("sample_aspect_ratio", Value::Null),
            ("sample_aspect_ratio", serde_json::json!("2:2")),
            ("sample_aspect_ratio", serde_json::json!("100:101")),
            ("width", serde_json::json!(63)),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("side_data_list", serde_json::json!([{"rotation":90}])),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        let mut outside = base.clone();
        outside["format"]["format_name"] = "mov".into();
        assert!(matches!(admit(&outside), Err(VideoError::Unsupported(_))));
        for value in [
            serde_json::json!(true),
            serde_json::json!(1),
            serde_json::json!({}),
        ] {
            let mut raw = base.clone();
            raw["streams"][0]["tags"]["alpha_mode"] = value;
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))));
        }
        base["streams"][0]["tags"]["ALPHA_MODE"] = "0".into();
        assert!(matches!(admit(&base), Err(VideoError::Protocol(_))));
    }

    #[test]
    fn vp9_alpha_retains_source_alpha_and_selects_input_decoder() {
        for key in ["alpha_mode", "ALPHA_MODE", "Alpha_Mode"] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0]["tags"] = serde_json::json!({(key):"1"});
            let info = admit(&raw).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            let graph = info.decode_filter(None).unwrap();
            assert!(
                graph.starts_with("split=2[vp9color][vp9sourcealpha];[vp9sourcealpha]alphaextract")
            );
            assert!(graph.contains("[vp9rgb][vp9alpha]alphamerge,format=rgba"));
            assert!(!graph.contains("lut=a=255"));
            let mut command = Command::new("/usr/bin/ffmpeg");
            info.configure_input_decoder(&mut command);
            command.args(["-i", crate::ffmpeg_input::stdin_path().unwrap()]);
            assert_eq!(
                command
                    .get_args()
                    .map(|arg| arg.to_str().unwrap())
                    .collect::<Vec<_>>(),
                vec![
                    "-c:v",
                    "libvpx-vp9",
                    "-i",
                    crate::ffmpeg_input::stdin_path().unwrap()
                ]
            );
        }
        let mut opaque = vp9_alpha_facts();
        opaque["streams"][0]["tags"]["alpha_mode"] = "0".into();
        let info = admit(&opaque).unwrap();
        assert_eq!(info.alpha, VideoAlphaMode::Opaque);
        assert_eq!(
            info.rgba_filter().unwrap(),
            "colorspace=ispace=bt709:itrc=iec61966-2-1:iprimaries=bt709:irange=tv:all=bt709:trc=iec61966-2-1:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255"
        );
        let mut command = Command::new("/usr/bin/ffmpeg");
        info.configure_input_decoder(&mut command);
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn vp9_alpha_sar_uses_typed_geometry_and_existing_high_precision_suffix() {
        let identity = admit(&vp9_alpha_facts()).unwrap();
        for (sar, width) in [("2:1", 128), ("3:2", 96), ("100:101", 63), ("128:129", 64)] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0]["sample_aspect_ratio"] = sar.into();
            let info = admit(&raw).unwrap();
            assert_eq!((info.width, info.height), (width, 64));
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            assert!(
                info.rgba_filter()
                    .unwrap()
                    .starts_with(identity.rgba_filter().unwrap())
            );
            assert!(
                info.rgba_filter()
                    .unwrap()
                    .contains("format=gbrap16le,premultiply=inplace=1:planes=7")
            );
            assert!(info.rgba_filter().unwrap().contains("flags=bilinear+accurate_rnd+bitexact,format=gbrap16le,unpremultiply=inplace=1:planes=7,format=rgba,setsar=1"));
            assert_eq!(info.libvpx_alpha_decoder(), Some("libvpx-vp9"));
            assert!(
                info.rgba_filter().unwrap().find("alphaextract").unwrap()
                    < info.rgba_filter().unwrap().find("premultiply=").unwrap()
            );
        }
    }

    #[test]
    fn vp9_alpha_sar_refuses_implicit_aspect_rotation_and_other_alpha_codecs() {
        for sar in [
            serde_json::Value::Null,
            "unknown".into(),
            "0:1".into(),
            "-1:1".into(),
            "1:0".into(),
            true.into(),
        ] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0]["sample_aspect_ratio"] = sar;
            assert!(admit(&raw).is_err());
        }
        let mut raw = vp9_alpha_facts();
        raw["streams"][0]["sample_aspect_ratio"] = "2:1".into();
        raw["streams"][0]["tags"]["rotate"] = "180".into();
        assert!(admit(&raw).is_err());
        raw["streams"][0]["tags"]
            .as_object_mut()
            .unwrap()
            .remove("rotate");
        raw["streams"][0]["codec_name"] = "vp8".into();
        assert!(admit(&raw).is_err());
        raw["streams"][0]["codec_name"] = "ffv1".into();
        raw["streams"][0]["pix_fmt"] = "yuva420p".into();
        assert!(admit(&raw).is_err());
    }

    #[test]
    fn vp9_alpha_refuses_unproven_variants_before_decode() {
        for (key, value) in [
            ("codec_name", "av1"),
            ("pix_fmt", "yuva420p"),
            ("pix_fmt", "yuv420p10le"),
            ("pix_fmt", "yuv444p"),
            ("field_order", "unknown"),
            ("field_order", "tt"),
            ("sample_aspect_ratio", "0:1"),
            ("color_transfer", "smpte2084"),
        ] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0][key] = value.into();
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}={value}"
            );
        }
        for value in [
            serde_json::json!(true),
            serde_json::json!(1),
            serde_json::json!({}),
        ] {
            let mut raw = vp9_alpha_facts();
            raw["streams"][0]["tags"]["alpha_mode"] = value;
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))));
        }
        let mut raw = vp9_alpha_facts();
        raw["streams"][0]["width"] = 63.into();
        assert!(matches!(admit(&raw), Err(VideoError::Unsupported(_))));
        raw = vp9_alpha_facts();
        raw["streams"][0]["tags"]["ALPHA_MODE"] = "0".into();
        assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))));
    }

    #[test]
    fn alpha_lossless_packed_is_straight_without_lut_and_opaque_graph_unchanged() {
        for (codec, format) in [
            ("ffv1", "bgra"),
            ("ffv1", "rgba"),
            ("qtrle", "argb"),
            ("qtrle", "abgr"),
        ] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{
                "width":8,"height":4,"codec_name":codec,"pix_fmt":format}]}))
            .unwrap();
            let info = parse(&raw).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            assert_eq!(info.decode_filter(None).unwrap(), "format=rgba");
        }
        let info = parse(br#"{"streams":[{"width":8,"height":4,"pix_fmt":"rgb24"}]}"#).unwrap();
        assert_eq!(info.alpha, VideoAlphaMode::Opaque);
        assert_eq!(info.decode_filter(None).unwrap(), "format=rgba,lut=a=255");
    }
    #[test]
    fn alpha_unproven_marker_and_malformed_facts_fail_before_decode() {
        for value in [
            serde_json::json!(1),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{"width":8,"height":4,
                "pix_fmt":"rgb24","tags":{"alpha_mode":value}}]}))
            .unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Protocol(_))));
        }
        for (codec, format, marker) in [
            ("vp8", "yuv420p", "1"),
            ("vp9", "yuv420p", "1"),
            ("ffv1", "bgra", "0"),
            ("h264", "rgba", "1"),
            ("vp9", "yuva420p", "1"),
            ("ffv1", "bgra", "unknown"),
        ] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{"width":8,"height":4,
                "codec_name":codec,"pix_fmt":format,"tags":{"alpha_mode":marker}}]}))
            .unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Unsupported(_))));
        }
        for marker in [serde_json::Value::Null, serde_json::json!("0")] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{"width":8,"height":4,
                "pix_fmt":"rgb24","tags":{"alpha_mode":marker}}]}))
            .unwrap();
            assert_eq!(parse(&raw).unwrap().alpha, VideoAlphaMode::Opaque);
        }
        let raw = br#"{"streams":[{"width":8,"height":4,"pix_fmt":"rgb24","tags":17}]}"#;
        assert!(matches!(parse(raw), Err(VideoError::Protocol(_))));
        let raw=br#"{"streams":[{"width":8,"height":8,"pix_fmt":"bgra","codec_name":"ffv1","field_order":"tt"}]}"#;
        assert!(matches!(parse(raw), Err(VideoError::Unsupported(_))));
    }
    #[test]
    fn alpha_tag_key_case_and_contradictory_duplicates_cannot_hide_marker() {
        for key in ["alpha_mode", "ALPHA_MODE", "Alpha_Mode"] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{"width":8,"height":4,
                "pix_fmt":"yuv420p","codec_name":"vp9","tags":{(key):"1"}}]}))
            .unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Unsupported(_))));
        }
        let raw=br#"{"streams":[{"width":8,"height":4,"pix_fmt":"yuv420p","tags":{"alpha_mode":"0","ALPHA_MODE":"1"}}]}"#;
        assert!(matches!(parse(raw), Err(VideoError::Protocol(_))));
    }
    #[test]
    fn alpha_sar_carry_retains_packed_profile_and_vp9_explicit_sar() {
        for (codec, pixel) in [("ffv1", "bgra"), ("qtrle", "argb")] {
            for (sar, width) in [("2:1", 16), ("2:3", 5), ("100:101", 8)] {
                let raw = serde_json::json!({"streams":[{"width":8,"height":4,"codec_name":codec,"pix_fmt":pixel,"sample_aspect_ratio":sar}]});
                let info = admit(&raw).unwrap();
                assert_eq!(info.alpha, VideoAlphaMode::Straight);
                assert_eq!((info.width, info.height), (width, 4));
                assert_eq!(
                    info.rgba_filter().unwrap(),
                    format!(
                        "format=rgba,format=gbrap16le,premultiply=inplace=1:planes=7,scale=w={width}:h=4:flags=bilinear+accurate_rnd+bitexact,format=gbrap16le,unpremultiply=inplace=1:planes=7,format=rgba,setsar=1"
                    )
                );
                assert_eq!(info.sample_aspect, crate::geometry::SampleAspect::Resampled);
            }
        }
        for sar in ["unknown", "0:1", "1:1", "2:2"] {
            let raw=serde_json::to_vec(&serde_json::json!({"streams":[{"width":8,"height":4,
                "codec_name":"ffv1","pix_fmt":"bgra","sample_aspect_ratio":sar,"tags":{"rotate":"90"}}]})).unwrap();
            let info = parse(&raw).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            assert_eq!((info.width, info.height), (4, 8));
            assert_eq!(
                info.decode_filter(None).unwrap(),
                "format=rgba,transpose=cclock,setsar=1"
            );
        }
        let opaque=br#"{"streams":[{"width":8,"height":4,"pix_fmt":"rgb24","sample_aspect_ratio":"2:1"}]}"#;
        let info = parse(opaque).unwrap();
        assert_eq!(info.alpha, VideoAlphaMode::Opaque);
        assert!(
            info.decode_filter(None)
                .unwrap()
                .contains("scale=w=16:h=4:flags=bicubic")
        );
        // VP9 alpha admits explicit SAR since 3721556 (typed geometry, see
        // vp9_alpha_sar_uses_typed_geometry_and_existing_high_precision_suffix);
        // an implicit/unknown aspect is still refused.
        let mut vp9 = vp9_alpha_facts();
        for sar in ["2:1", "100:101", "2:2", "1:1"] {
            vp9["streams"][0]["sample_aspect_ratio"] = sar.into();
            let info = admit(&vp9).unwrap();
            assert_eq!(info.alpha, VideoAlphaMode::Straight);
            assert!(info.rgba_filter().unwrap().starts_with("split=2[vp9color]"));
        }
        vp9["streams"][0]["sample_aspect_ratio"] = "unknown".into();
        assert!(matches!(admit(&vp9), Err(VideoError::Unsupported(_))));
    }

    #[test]
    fn rgb_high_depth_preserves_sdr_policy_and_explicit_reduction_graph() {
        for pixel in ["gbrp10le", "gbrp12le", "gbrp16le", "rgb48le", "bgr48le"] {
            let mut raw = serde_json::json!({"streams":[{"width":64,"height":32,"pix_fmt":pixel,"field_order":"progressive"}]});
            let before = raw.clone();
            let info = admit(&raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!(info.alpha, VideoAlphaMode::Opaque);
            assert_eq!(
                info.rgba_filter().unwrap(),
                "scale=w=iw:h=ih:in_range=full:out_range=full:flags=bilinear+accurate_rnd+bitexact,format=rgba,lut=a=255"
            );
            assert_eq!(
                info.color_assumptions,
                vec![
                    "untagged RGB range assumed full",
                    "untagged RGB matrix assumed identity",
                    "untagged RGB transfer assumed sRGB",
                    "untagged RGB primaries assumed BT.709/sRGB"
                ]
            );
            assert_eq!(info.encoder_time_base(), "demux");
            assert!(!hardware_candidate(&raw, &info));
            assert!(!zero_copy_candidate(&raw, &info, true));
            for (key, value) in [
                ("color_range", "pc"),
                ("color_space", "gbr"),
                ("color_transfer", "iec61966-2-1"),
                ("color_primaries", "bt709"),
                ("sample_aspect_ratio", "2:1"),
            ] {
                raw["streams"][0][key] = value.into();
            }
            let info = admit(&raw).unwrap();
            assert!(info.color_assumptions.is_empty());
            assert_eq!(
                info.decode_filter(Some(100_000_000)).unwrap(),
                "trim=start=0.100000000,scale=w=iw:h=ih:in_range=full:out_range=full:flags=bilinear+accurate_rnd+bitexact,format=rgba,lut=a=255,scale=w=128:h=32:flags=bicubic,setsar=1"
            );
        }
        let info =
            admit(&serde_json::json!({"streams":[{"width":64,"height":32,"pix_fmt":"gbrp"}]}))
                .unwrap();
        assert_eq!(info.rgba_filter().unwrap(), "format=rgba,lut=a=255");
    }

    #[test]
    fn rgb_high_depth_refuses_alpha_hdr_be_float_and_interlaced_inputs() {
        let base = serde_json::json!({"streams":[{"width":64,"height":32,"pix_fmt":"gbrp10le","field_order":"progressive"}]});
        for (key, value) in [
            ("pix_fmt", serde_json::json!("gbrp10be")),
            ("pix_fmt", serde_json::json!("gbrp14le")),
            ("pix_fmt", serde_json::json!("gbrpf32le")),
            ("pix_fmt", serde_json::json!("gbrap10le")),
            ("pix_fmt", serde_json::json!("rgba64le")),
            ("pix_fmt", serde_json::json!("rgb48be")),
            ("color_range", serde_json::json!("tv")),
            ("color_space", serde_json::json!("bt709")),
            ("color_transfer", serde_json::json!("bt709")),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("field_order", serde_json::json!("tt")),
            ("field_order", Value::Null),
            ("field_order", serde_json::json!("unknown")),
            ("tags", serde_json::json!({"alpha_mode":"1"})),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        for key in [
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = serde_json::json!(16);
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))), "{key}");
        }
    }

    #[test]
    fn sdr12_interlaced_preserves_parity_depth_and_seek_order() {
        for pixel in ["yuv420p12le", "yuv422p12le", "yuv444p12le"] {
            for (field, parity) in [("tt", "tff"), ("tb", "tff"), ("bb", "bff"), ("bt", "bff")] {
                let raw = serde_json::json!({"streams":[{"width":64,"height":8,"pix_fmt":pixel,"field_order":field,"color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv","sample_aspect_ratio":"2:1"}]});
                let info = admit(&raw).unwrap();
                assert_eq!(info.alpha, VideoAlphaMode::Opaque);
                assert_eq!(info.encoder_time_base(), "filter");
                assert_eq!(
                    info.decode_filter(Some(140_000_000)).unwrap(),
                    format!(
                        "bwdif=mode=send_field:parity={parity}:deint=all,trim=start=0.140000000,{OLD_HD_FILTER},scale=w=128:h=8:flags=bicubic,setsar=1"
                    )
                );
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
        }
    }

    #[test]
    fn sdr12_interlaced_keeps_subsampled_plane_bounds() {
        for (pixel, width, height, accepted) in [
            ("yuv420p12le", 4, 8, false),
            ("yuv420p12le", 6, 8, true),
            ("yuv422p12le", 4, 8, false),
            ("yuv422p12le", 6, 8, true),
            ("yuv444p12le", 4, 8, true),
            ("yuv444p12le", 2, 8, false),
            ("yuv420p12le", 6, 10, false),
            ("yuv422p12le", 6, 10, true),
            ("yuv444p12le", 4, 6, false),
            ("yuv444p12le", 4, 9, false),
        ] {
            let raw = serde_json::json!({"streams":[{"width":width,"height":height,"pix_fmt":pixel,"field_order":"tt"}]});
            assert_eq!(admit(&raw).is_ok(), accepted, "{pixel} {width}x{height}");
        }
    }

    #[test]
    fn semiplanar_sdr_unpacks_same_depth_with_shared_color_defaults() {
        for (pixel, planar) in [("p010le", "yuv420p10le"), ("p012le", "yuv420p12le")] {
            let mut raw = nv12_hd_facts();
            raw["streams"][0]["pix_fmt"] = pixel.into();
            let before = raw.clone();
            let info = admit(&raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!(
                info.rgba_filter().unwrap(),
                format!("format={planar},{OLD_HD_FILTER}")
            );
            assert_eq!(
                info.color_assumptions,
                vec![
                    "untagged HD matrix assumed BT.709",
                    "untagged YUV transfer assumed BT.709/BT.601 SDR",
                    "untagged YUV primaries assumed BT.709/BT.601 by height",
                    "untagged YUV range assumed limited (full for yuvj)"
                ]
            );
            assert_eq!(info.alpha, VideoAlphaMode::Opaque);
            assert_eq!(info.encoder_time_base(), "demux");
            assert!(!hardware_candidate(&raw, &info));
            assert!(!zero_copy_candidate(&raw, &info, true));
            raw["streams"][0]["color_range"] = "pc".into();
            let info = admit(&raw).unwrap();
            assert_eq!(
                info.rgba_filter().unwrap(),
                format!(
                    "format={planar},colorspace=ispace=bt709:itrc=bt709:iprimaries=bt709:irange=pc:all=bt709:trc=bt709:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255"
                )
            );
            assert_eq!(info.color_assumptions.len(), 3);
        }
    }

    #[test]
    fn semiplanar_sdr_refuses_interlace_odd_hdr_alpha_and_other_depths() {
        let base = serde_json::json!({"streams":[{"width":64,"height":8,"pix_fmt":"p010le","field_order":"progressive"}]});
        for (key, value) in [
            ("pix_fmt", serde_json::json!("p010be")),
            ("pix_fmt", serde_json::json!("p012be")),
            ("pix_fmt", serde_json::json!("p016le")),
            ("field_order", serde_json::json!("tt")),
            ("field_order", Value::Null),
            ("field_order", serde_json::json!("unknown")),
            ("width", serde_json::json!(63)),
            ("height", serde_json::json!(7)),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("tags", serde_json::json!({"alpha_mode":"1"})),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        let mut malformed = base;
        malformed["streams"][0]["color_range"] = serde_json::json!(10);
        assert!(matches!(admit(&malformed), Err(VideoError::Protocol(_))));
    }

    #[test]
    fn sdr12_progressive_reuses_old_literal_sdr_graph_defaults_and_ranges() {
        for pixel in ["yuv420p12le", "yuv422p12le", "yuv444p12le"] {
            for (height, matrix, matrix_assumption) in [
                (576, "smpte170m", "untagged SD matrix assumed BT.601"),
                (578, "bt709", "untagged HD matrix assumed BT.709"),
            ] {
                let raw = serde_json::json!({"streams":[{"width":64,"height":height,"pix_fmt":pixel,"field_order":"progressive"}]});
                let info = admit(&raw).unwrap();
                assert_eq!(
                    info.rgba_filter().unwrap(),
                    format!(
                        "colorspace=ispace={matrix}:itrc={matrix}:iprimaries={matrix}:irange=tv:all=bt709:trc={matrix}:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255"
                    )
                );
                assert_eq!(
                    info.color_assumptions,
                    vec![
                        matrix_assumption,
                        "untagged YUV transfer assumed BT.709/BT.601 SDR",
                        "untagged YUV primaries assumed BT.709/BT.601 by height",
                        "untagged YUV range assumed limited (full for yuvj)"
                    ]
                );
                assert_eq!(info.alpha, VideoAlphaMode::Opaque);
                assert_eq!(info.encoder_time_base(), "demux");
                assert_eq!(
                    info.decode_filter(None).unwrap(),
                    info.rgba_filter().unwrap()
                );
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
            for range in ["tv", "pc"] {
                let raw = serde_json::json!({"streams":[{"width":64,"height":8,"codec_name":"h264","pix_fmt":pixel,"field_order":"progressive","sample_aspect_ratio":"2:1","chroma_location":"left","color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":range}]});
                let info = admit(&raw).unwrap();
                assert_eq!((info.width, info.height), (128, 8));
                assert!(info.color_assumptions.is_empty());
                assert_eq!(
                    info.decode_filter(Some(100_000_000)).unwrap(),
                    format!(
                        "trim=start=0.100000000,colorspace=ispace=bt709:itrc=bt709:iprimaries=bt709:irange={range}:all=bt709:trc=bt709:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba,lut=a=255,scale=w=128:h=8:flags=bicubic,setsar=1"
                    )
                );
                assert_eq!(info.encoder_time_base(), "demux");
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
        }
    }

    #[test]
    fn sdr12_refuses_odd_depth_alpha_hdr_and_malformed_color() {
        let base = serde_json::json!({"streams":[{"width":64,"height":8,"pix_fmt":"yuv420p12le","field_order":"progressive"}]});
        for (key, value) in [
            ("width", serde_json::json!(63)),
            ("height", serde_json::json!(7)),
            ("pix_fmt", serde_json::json!("yuv420p12be")),
            ("pix_fmt", serde_json::json!("yuv422p14le")),
            ("pix_fmt", serde_json::json!("yuv444p16le")),
            ("pix_fmt", serde_json::json!("p016le")),
            ("pix_fmt", serde_json::json!("yuva444p12le")),
            ("tags", serde_json::json!({"alpha_mode":"1"})),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_space", serde_json::json!("bt2020nc")),
            ("color_primaries", serde_json::json!("bt2020")),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(
                matches!(admit(&raw), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        for (key, value) in [
            ("color_range", serde_json::json!(12)),
            ("color_transfer", serde_json::json!({})),
            ("field_order", serde_json::json!(false)),
        ] {
            let mut raw = base.clone();
            raw["streams"][0][key] = value;
            assert!(matches!(admit(&raw), Err(VideoError::Protocol(_))), "{key}");
        }
    }

    #[test]
    fn sdr10_progressive_planar_reuses_exact_sdr_filter_and_defaults() {
        for format in ["yuv420p10le", "yuv422p10le", "yuv444p10le"] {
            for height in [576, 578] {
                let raw = serde_json::to_vec(
                    &serde_json::json!({"streams":[{"width":64,"height":height,"pix_fmt":format}]}),
                )
                .unwrap();
                let ten = parse(&raw).unwrap();
                let raw=serde_json::to_vec(&serde_json::json!({"streams":[{"width":64,"height":height,"pix_fmt":"yuv420p"}]})).unwrap();
                let eight = parse(&raw).unwrap();
                assert_eq!(ten.alpha, VideoAlphaMode::Opaque);
                assert_eq!(ten.rgba_filter().unwrap(), eight.rgba_filter().unwrap());
                assert_eq!(ten.color_assumptions, eight.color_assumptions);
                assert_eq!(ten.encoder_time_base(), "demux");
            }
        }
    }
    #[test]
    fn sdr10_unsupported_hdr_alpha_depth_and_malformed_tags_refused() {
        for format in ["yuv420p10be", "yuv422p14le", "p010le", "yuva444p10le"] {
            let raw = serde_json::to_vec(
                &serde_json::json!({"streams":[{"width":64,"height":32,"pix_fmt":format}]}),
            )
            .unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Unsupported(_))));
        }
        for extra in [
            serde_json::json!({"color_transfer":"smpte2084"}),
            serde_json::json!({"color_transfer":"arib-std-b67"}),
            serde_json::json!({"color_primaries":"bt2020"}),
            serde_json::json!({"color_space":"bt2020nc"}),
            serde_json::json!({"tags":{"alpha_mode":"1"}}),
        ] {
            let mut stream = serde_json::json!({"width":64,"height":32,"pix_fmt":"yuv444p10le"});
            stream.as_object_mut().unwrap().extend(
                extra
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[stream]})).unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Unsupported(_))));
        }
        let raw =
            br#"{"streams":[{"width":64,"height":32,"pix_fmt":"yuv444p10le","color_range":17}]}"#;
        assert!(matches!(parse(raw), Err(VideoError::Protocol(_))));
    }
    #[test]
    fn sdr10_interlaced_parity_seek_and_timebase_preserve_filter_order() {
        for pixel in ["yuv420p10le", "yuv422p10le", "yuv444p10le"] {
            for (order, mode, parity) in [
                ("tt", Deinterlace::TopFirst, "tff"),
                ("tb", Deinterlace::TopFirst, "tff"),
                ("bb", Deinterlace::BottomFirst, "bff"),
                ("bt", Deinterlace::BottomFirst, "bff"),
            ] {
                let raw = serde_json::json!({"streams":[{"width":64,"height":8,"codec_name":"h264","pix_fmt":pixel,"field_order":order,"sample_aspect_ratio":"2:1","chroma_location":"left","color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv"}]});
                let info = admit(&raw).unwrap();
                assert_eq!(info.alpha, VideoAlphaMode::Opaque);
                assert_eq!(info.deinterlace, mode);
                assert_eq!(info.encoder_time_base(), "filter");
                assert_eq!((info.width, info.height), (128, 8));
                assert_eq!(
                    info.decode_filter(Some(140_000_000)).unwrap(),
                    format!(
                        "bwdif=mode=send_field:parity={parity}:deint=all,trim=start=0.140000000,{OLD_HD_FILTER},scale=w=128:h=8:flags=bicubic,setsar=1"
                    )
                );
                assert_eq!(
                    info.decode_filter(None).unwrap(),
                    format!(
                        "bwdif=mode=send_field:parity={parity}:deint=all,{OLD_HD_FILTER},scale=w=128:h=8:flags=bicubic,setsar=1"
                    )
                );
                assert!(!hardware_candidate(&raw, &info));
                assert!(!zero_copy_candidate(&raw, &info, true));
            }
        }
    }

    #[test]
    fn sdr10_interlaced_plane_boundaries_and_refusals_remain_explicit() {
        for (pixel, width, height, accepted) in [
            ("yuv420p10le", 4, 8, false),
            ("yuv420p10le", 6, 8, true),
            ("yuv422p10le", 4, 8, false),
            ("yuv422p10le", 6, 8, true),
            ("yuv444p10le", 4, 8, true),
            ("yuv444p10le", 2, 8, false),
            ("yuv420p10le", 6, 10, false),
            ("yuv422p10le", 6, 10, true),
            ("yuv444p10le", 4, 6, false),
            ("yuv444p10le", 4, 9, false),
        ] {
            let raw = serde_json::json!({"streams":[{"width":width,"height":height,"pix_fmt":pixel,"field_order":"tt"}]});
            assert_eq!(admit(&raw).is_ok(), accepted, "{pixel} {width}x{height}");
        }
        let raw = serde_json::json!({"streams":[{"width":64,"height":8,"pix_fmt":"yuv420p10le","field_order":"tt"}]});
        for (key, value) in [
            ("pix_fmt", serde_json::json!("p010le")),
            ("pix_fmt", serde_json::json!("yuv420p10be")),
            ("pix_fmt", serde_json::json!("yuv444p14le")),
            ("pix_fmt", serde_json::json!("yuva420p10le")),
            ("pix_fmt", serde_json::json!("rgb24")),
            ("color_transfer", serde_json::json!("smpte2084")),
            ("color_transfer", serde_json::json!("arib-std-b67")),
            ("color_space", serde_json::json!("bt2020nc")),
            ("color_primaries", serde_json::json!("bt2020")),
            ("tags", serde_json::json!({"alpha_mode":"1"})),
        ] {
            let mut broken = raw.clone();
            broken["streams"][0][key] = value;
            assert!(
                matches!(admit(&broken), Err(VideoError::Unsupported(_))),
                "{key}"
            );
        }
        for (key, value) in [
            ("field_order", serde_json::json!(true)),
            ("field_order", serde_json::json!({})),
            ("color_transfer", serde_json::json!(10)),
        ] {
            let mut broken = raw.clone();
            broken["streams"][0][key] = value;
            assert!(
                matches!(admit(&broken), Err(VideoError::Protocol(_))),
                "{key}"
            );
        }
    }

    fn source(extra: &str) -> Vec<u8> {
        format!(r#"{{"streams":[{{"width":1920,"height":1080,"pix_fmt":"yuv420p",{extra}}}]}}"#)
            .into_bytes()
    }

    #[test]
    fn rejected_sources_retain_raw_hdr_transform_and_aspect_facts() {
        let output = br#"{"format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2"},"streams":[{"width":1920,"height":1080,"pix_fmt":"yuv420p10le","profile":"Main 10","bits_per_raw_sample":"10","sample_aspect_ratio":"4:3","color_transfer":"smpte2084","color_primaries":"bt2020","tags":{"rotate":"90"},"side_data_list":[{"side_data_type":"Display Matrix","rotation":90,"displaymatrix":"raw matrix"},{"side_data_type":"Mastering display metadata","max_luminance":"1000/1"},{"side_data_type":"Content light level metadata","max_content":1000}]}]}"#;
        let metadata = metadata(output).unwrap();
        assert!(matches!(
            metadata.admit_sdr(),
            Err(VideoError::Unsupported(
                "video display transform or side data"
            ))
        ));
        let stream = &metadata.facts()["streams"][0];
        assert_eq!(stream["profile"], "Main 10");
        assert_eq!(stream["color_transfer"], "smpte2084");
        assert_eq!(stream["side_data_list"][0]["rotation"], 90);
        assert_eq!(stream["side_data_list"][1]["max_luminance"], "1000/1");
        assert_eq!(stream["tags"]["rotate"], "90");
        assert!(stream["side_data_list"][1]["min_luminance"].is_null());
        assert!(super::metadata(br#"{"streams":[{"side_data_list":{}}]}"#).is_err());
        assert!(super::metadata(br#"{"streams":[{"side_data_list":[42]}]}"#).is_err());
        assert!(stream["chroma_location"].is_null());
    }

    #[test]
    fn metadata_missing_malformed_and_header_rates_do_not_invent_proofs() {
        assert!(metadata(b"{").is_err());
        assert!(metadata(br#"{"streams":{}}"#).is_err());
        assert!(metadata(&vec![b' '; 65537]).is_err());
        let absent = metadata(br#"{}"#).unwrap();
        assert!(absent.facts()["format"]["format_name"].is_null());
        assert!(matches!(
            admit(absent.facts()),
            Err(VideoError::Unsupported("input contains no video stream"))
        ));
        for (avg, nominal, candidate) in [
            ("24/1", "30/1", Some(true)),
            ("24/1", "48/2", None),
            ("0/0", "30/1", None),
        ] {
            let raw = format!(
                r#"{{"streams":[{{"avg_frame_rate":"{avg}","r_frame_rate":"{nominal}"}}]}}"#
            );
            assert_eq!(
                metadata(raw.as_bytes()).unwrap().vfr_header_candidate(),
                candidate
            );
        }
        let admitted = metadata(br#"{"format":{"format_name":"matroska,webm"},"streams":[{"width":640,"height":480,"pix_fmt":"yuv420p"}]}"#).unwrap();
        assert_eq!(admitted.admit_sdr().unwrap().width, 640);
        let excluded = metadata(br#"{"format":{"format_name":"mpegts"},"streams":[{"width":640,"height":480,"pix_fmt":"yuv420p"}]}"#).unwrap();
        assert!(matches!(
            excluded.admit_sdr(),
            Err(VideoError::Unsupported(
                "video container outside current whitelist"
            ))
        ));
    }

    #[test]
    fn local_file_gate_rejects_empty_nonregular_and_oversize_before_probe() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-video-metadata-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        assert!(matches!(
            local_file(&file),
            Err(VideoError::Limit("video file size"))
        ));
        file.set_len(8 * 1024 * 1024 * 1024 + 1).unwrap();
        assert!(matches!(
            local_file(&file),
            Err(VideoError::Limit("video file size"))
        ));
        std::fs::remove_file(path).unwrap();
        assert!(matches!(
            local_file(&File::open("/dev/null").unwrap()),
            Err(VideoError::Unsupported(_))
        ));
    }

    #[test]
    fn color_metadata_is_checked_before_conversion() {
        let info = parse(&source(r#""color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv""#)).unwrap();
        assert!(info.color_assumptions.is_empty());
        assert!(info.rgba_filter().unwrap().contains("trc=bt709"));
        assert!(parse(&source(r#""color_transfer":"smpte2084""#)).is_err());
        assert_eq!(
            parse(&source(r#""sample_aspect_ratio":"4:3""#))
                .unwrap()
                .width,
            2560
        );
        assert!(parse(&source(r#""field_order":"invalid""#)).is_err());
        assert_eq!(
            parse(&source(r#""nb_frames":"2591""#)).unwrap().packets,
            Some(2591)
        );
        assert_eq!(
            parse(&source(r#""nb_frames":"N/A""#)).unwrap().packets,
            None
        );
        assert!(parse(&source(r#""side_data_list":[{"rotation":90}]"#)).is_err());
        assert!(parse(br#"{"streams":[{"width":8192,"height":8192,"pix_fmt":"rgb24"}]}"#).is_err());
    }

    #[test]
    fn field_order_display_parity_graph_and_timebase_are_typed() {
        for (order, mode, parity) in [
            ("tt", Deinterlace::TopFirst, "tff"),
            ("tb", Deinterlace::TopFirst, "tff"),
            ("bb", Deinterlace::BottomFirst, "bff"),
            ("bt", Deinterlace::BottomFirst, "bff"),
        ] {
            let info = parse(&source(&format!(r#""field_order":"{order}""#))).unwrap();
            assert_eq!(info.deinterlace, mode);
            assert_eq!(info.encoder_time_base(), "filter");
            assert_eq!(
                info.decode_filter(Some(120_000_000)).unwrap(),
                format!(
                    "bwdif=mode=send_field:parity={parity}:deint=all,trim=start=0.120000000,{}",
                    info.rgba_filter().unwrap()
                )
            );
        }
        for field in [
            "",
            r#""field_order":null"#,
            r#""field_order":"unknown""#,
            r#""field_order":"progressive""#,
        ] {
            let raw = if field.is_empty() {
                source(r#""codec_name":"h264""#)
            } else {
                source(field)
            };
            let info = parse(&raw).unwrap();
            assert_eq!(info.deinterlace, Deinterlace::Progressive);
            assert_eq!(info.encoder_time_base(), "demux");
            assert_eq!(
                info.decode_filter(None).unwrap(),
                info.rgba_filter().unwrap()
            );
            assert_eq!(
                info.decode_filter(Some(120_000_000)).unwrap(),
                format!("trim=start=0.120000000,{}", info.rgba_filter().unwrap())
            );
        }
        for malformed in ["7", "{}", "[]", "true"] {
            assert!(matches!(
                parse(&source(&format!(r#""field_order":{malformed}"#))),
                Err(VideoError::Protocol(_))
            ));
        }
        let narrow =
            br#"{"streams":[{"width":2,"height":64,"pix_fmt":"yuv444p","field_order":"tt"}]}"#;
        assert!(matches!(parse(narrow), Err(VideoError::Unsupported(_))));
        for (format, height) in [("rgb24", 64), ("nv12", 64), ("yuv444p", 7), ("yuv420p", 10)] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{"width":64,"height":height,"pix_fmt":format,"field_order":"tt"}]})).unwrap();
            assert!(matches!(parse(&raw), Err(VideoError::Unsupported(_))));
        }
    }

    #[test]
    fn interlaced_minimum_width_accounts_for_each_chroma_plane() {
        for pixel_format in ["yuv420p", "yuv422p", "yuvj420p", "yuvj422p"] {
            for width in [4, 6] {
                let raw = serde_json::to_vec(&serde_json::json!({"streams":[{
                    "width":width,"height":8,"pix_fmt":pixel_format,"field_order":"tt"
                }]}))
                .unwrap();
                let result = parse(&raw);
                if width == 4 {
                    assert!(
                        matches!(
                            result,
                            Err(VideoError::Unsupported("deinterlace field plane extent"))
                        ),
                        "{pixel_format}"
                    );
                } else {
                    assert!(result.is_ok(), "six-column {pixel_format}");
                }
            }
        }
        for (pixel_format, field_order) in [
            ("yuv444p", "tt"),
            ("yuvj444p", "tt"),
            ("yuv420p", "progressive"),
            ("yuv422p", "progressive"),
        ] {
            let raw = serde_json::to_vec(&serde_json::json!({"streams":[{
                "width":4,"height":8,"pix_fmt":pixel_format,"field_order":field_order
            }]}))
            .unwrap();
            assert!(
                parse(&raw).is_ok(),
                "four-column {field_order} {pixel_format}"
            );
        }
    }

    // Constructed metadata branch coverage only: these are not real-container
    // facts and do not close the two missing-range fixture NOT_VERIFIED cases.
    fn constructed_color_facts(
        height: u32,
        pixel_format: &str,
        fields: Option<Value>,
    ) -> VideoMetadata {
        let mut stream = serde_json::json!({"width":64,"height":height,"pix_fmt":pixel_format});
        if let Some(fields) = fields {
            for key in [
                "color_space",
                "color_transfer",
                "color_primaries",
                "color_range",
            ] {
                stream[key] = fields.clone(); // Four independently owned JSON scalar facts.
            }
        }
        metadata(
            &serde_json::to_vec(&serde_json::json!({
                "format":{"format_name":"matroska"},"streams":[stream]
            }))
            .expect("constructed JSON serializes"),
        )
        .expect("constructed metadata structure")
    }

    #[test]
    fn constructed_metadata_branch_yuvj_missing_colors_uses_source_height_and_full_range() {
        // Full-range BT.709 is the RGBA step's own input; BT.601 is converted to it first.
        let to_rgba = "scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba";
        for (height, matrix, transfer, primaries, filter, matrix_assumption) in [
            (
                576,
                YuvMatrix::Smpte170m,
                YuvTransfer::Smpte170m,
                YuvPrimaries::Smpte170m,
                format!(
                    "colorspace=ispace=smpte170m:itrc=smpte170m:iprimaries=smpte170m:irange=pc:all=bt709:trc=smpte170m:range=pc:format=yuv444p,{to_rgba}"
                ),
                "untagged SD matrix assumed BT.601",
            ),
            (
                578,
                YuvMatrix::Bt709,
                YuvTransfer::Bt709,
                YuvPrimaries::Bt709,
                to_rgba.to_owned(),
                "untagged HD matrix assumed BT.709",
            ),
        ] {
            for fields in [
                None,
                Some(Value::Null),
                Some(Value::String("unknown".to_owned())),
            ] {
                let facts = constructed_color_facts(height, "yuvj444p", fields);
                let info = facts.admit_sdr().expect("constructed 8-bit SDR admitted");
                assert_eq!(
                    info.yuv_color(),
                    Some(ResolvedYuvColor::Sdr(SdrYuvColor {
                        matrix,
                        transfer,
                        primaries,
                        range: YuvRange::Full,
                    })),
                    "source height {height}"
                );
                assert_eq!(
                    info.rgba_filter().unwrap(),
                    format!("{filter},lut=a=255"),
                    "source height {height}"
                );
                assert_eq!(
                    info.color_assumptions,
                    [
                        matrix_assumption,
                        "untagged YUV transfer assumed BT.709/BT.601 SDR",
                        "untagged YUV primaries assumed BT.709/BT.601 by height",
                        "untagged YUV range assumed limited (full for yuvj)",
                    ]
                );
            }
        }
    }

    #[test]
    fn malformed_color_field_types_are_retained_raw_but_never_admitted_as_missing() {
        for key in [
            "color_space",
            "color_transfer",
            "color_primaries",
            "color_range",
        ] {
            for malformed in [
                serde_json::json!(7),
                serde_json::json!({}),
                serde_json::json!([]),
                serde_json::json!(true),
            ] {
                let mut facts = constructed_color_facts(576, "yuvj444p", None);
                facts.raw["streams"][0][key] = malformed.clone();
                // Preserve the original diagnostic fact; reject only at admission.
                assert_eq!(facts.facts()["streams"][0][key], malformed);
                assert!(
                    matches!(
                        facts.admit_sdr(),
                        Err(VideoError::Protocol(
                            "probe color field must be string or null"
                        ))
                    ),
                    "field {key}"
                );
                assert!(
                    matches!(
                        admit(facts.facts()),
                        Err(VideoError::Protocol(
                            "probe color field must be string or null"
                        ))
                    ),
                    "production field {key}"
                );
            }
        }
    }

    #[test]
    fn constructed_metadata_branch_range_default_override_and_unsupported_string() {
        let limited = constructed_color_facts(576, "yuv444p", None)
            .admit_sdr()
            .expect("constructed ordinary YUV admitted");
        assert!(limited.rgba_filter().unwrap().contains(":irange=tv:"));
        let mut facts = constructed_color_facts(576, "yuvj444p", None);
        facts.raw["streams"][0]["color_range"] = serde_json::json!("tv");
        let overridden = facts
            .admit_sdr()
            .expect("explicit limited range overrides legacy format");
        assert!(overridden.rgba_filter().unwrap().contains(":irange=tv:"));
        assert_eq!(overridden.color_assumptions.len(), 3);
        assert!(
            !overridden
                .color_assumptions
                .contains(&"untagged YUV range assumed limited (full for yuvj)")
        );
        facts.raw["streams"][0]["color_range"] = serde_json::json!("wide");
        assert!(matches!(facts.admit_sdr(), Err(VideoError::Unsupported(_))));
    }

    #[test]
    #[ignore = "requires private accepted VID01A 43-case receipt; no media access"]
    fn replay_accepted_vid01a_color_facts_without_probe_or_decode() {
        use std::io::Read;
        let path = std::env::var_os("WLR_VIDEO_ACCEPTED_FACTS_JSON")
            .expect("explicit private accepted VID01A receipt required");
        let file = std::fs::File::open(path).expect("open accepted facts artifact");
        let mut bytes = Vec::new();
        file.take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .expect("bounded facts read");
        assert!(bytes.len() <= 16 * 1024 * 1024, "bounded facts replay");
        let receipt: Value = serde_json::from_slice(&bytes).expect("accepted facts JSON");
        let records = receipt["results"]
            .as_array()
            .expect("accepted case results");
        assert_eq!(records.len(), 43, "accepted VID01A denominator");
        let mut ids = std::collections::BTreeSet::new();
        for record in records {
            let id = record["case_id"].as_str().expect("case identity");
            assert!(ids.insert(id), "duplicate case {id}");
            // Replay preserved normalized raw facts directly, avoiding a second
            // normalization pass, and never opening the original media.
            let metadata = VideoMetadata {
                raw: record["facts"].clone(),
            };
            let info = metadata.admit_sdr().expect("accepted facts admission");
            let prior = &record["admission"];
            assert_eq!(prior["status"], "admitted", "original status {id}");
            assert_eq!(
                serde_json::json!({"width":info.width,"height":info.height,"codec":info.codec,
                "color_assumptions":info.color_assumptions}),
                serde_json::json!({
                "width":prior["width"],"height":prior["height"],"codec":prior["codec"],
                "color_assumptions":prior["color_assumptions"]}),
                "accepted policy compatibility {id}"
            );
        }
    }

    #[test]
    fn zero_copy_admits_the_closed_codec_profile_list_at_its_bit_depths() {
        let facts = |codec: &str, profile: Option<&str>, pix_fmt: &str| {
            let mut raw = nv12_hd_facts();
            let stream = &mut raw["streams"][0];
            stream["codec_name"] = codec.into();
            stream["profile"] = profile.map_or(Value::Null, Value::from);
            stream["pix_fmt"] = pix_fmt.into();
            raw
        };
        let admitted = |raw: &Value, p010: bool| {
            let info = admit(raw).unwrap();
            zero_copy_candidate(raw, &info, p010)
        };
        for (codec, profile, pix_fmt) in [
            ("h264", "High", "yuv420p"),
            ("h264", "Main", "yuv420p"),
            ("h264", "Constrained Baseline", "yuv420p"),
            ("h264", "High", "yuvj420p"),
            ("hevc", "Main", "yuv420p"),
            ("av1", "Main", "yuv420p"),
        ] {
            let raw = facts(codec, Some(profile), pix_fmt);
            for p010 in [false, true] {
                assert!(admitted(&raw, p010), "{codec} {profile} {pix_fmt}");
            }
        }
        // 10-bit profiles: P010 frames, so only for a consumer that takes P010.
        for (codec, profile) in [("hevc", "Main 10"), ("av1", "Main")] {
            let raw = facts(codec, Some(profile), "yuv420p10le");
            assert!(admitted(&raw, true), "{codec} {profile}");
            assert!(!admitted(&raw, false), "{codec} {profile} without P010");
        }
        for (codec, profile, pix_fmt) in [
            ("h264", Some("High 10"), "yuv420p10le"),
            ("h264", Some("Baseline"), "yuv420p"),
            ("h264", None, "yuv420p"),
            ("hevc", Some("Main 10"), "yuv420p"),
            ("hevc", Some("Main"), "yuv420p10le"),
            ("hevc", Some("Rext"), "yuv420p"),
            ("vp9", Some("Profile 0"), "yuv420p"),
            ("vp9", Some("Profile 2"), "yuv420p10le"),
            ("av1", Some("High"), "yuv420p"),
            ("av1", None, "yuv420p10le"),
            ("mpeg2video", Some("Main"), "yuv420p"),
            ("vp8", Some("0"), "yuv420p"),
            ("hevc", Some("Main 10"), "yuv420p12le"),
        ] {
            let raw = facts(codec, profile, pix_fmt);
            if let Ok(info) = admit(&raw) {
                assert!(
                    !zero_copy_candidate(&raw, &info, true),
                    "{codec} {profile:?} {pix_fmt}"
                );
            }
        }
    }
}

#[cfg(test)]
mod hardware_tests {
    use super::*;
    #[test]
    fn backend_probe_requires_explicit_h264_opaque_8bit420_progressive_facts() {
        let raw = serde_json::json!({"streams":[{"width":64,"height":32,
            "codec_name":"h264","pix_fmt":"yuv420p","field_order":"progressive"}]});
        let info = admit(&raw).unwrap();
        assert!(hardware_candidate(&raw, &info));
        for (key, values) in [
            (
                "field_order",
                vec![
                    Value::Null,
                    serde_json::json!("unknown"),
                    serde_json::json!("tt"),
                ],
            ),
            (
                "pix_fmt",
                vec![
                    serde_json::json!("yuv420p10le"),
                    serde_json::json!("yuv444p"),
                    serde_json::json!("bgra"),
                ],
            ),
            (
                "codec_name",
                vec![
                    serde_json::json!("vp8"),
                    serde_json::json!("hevc"),
                    Value::Null,
                ],
            ),
        ] {
            for value in values {
                let mut changed = raw.clone();
                changed["streams"][0][key] = value;
                assert!(!hardware_candidate(&changed, &info), "{changed}");
            }
        }
        let mut straight = info;
        straight.alpha = VideoAlphaMode::Straight;
        assert!(!hardware_candidate(&raw, &straight));
    }
}
