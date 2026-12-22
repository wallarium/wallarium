//! The hardware decode helper process: decode of its stdin file through VA-API or
//! Vulkan Video, frames out as dmabufs (decisions `video/vaapi-decode`,
//! `video/nvidia-vulkan-video`).
//!
//! Runs as its own process so a crash in libavcodec on an untrusted stream
//! ends only the helper; the owner falls back to the CPU decoder. Transport is
//! the one in [`wlr_video::hw::protocol`]. The owner sets the frame limit for this run.
//! At the limit the helper blocks until the owner releases a frame.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};

use crate::ffi::{Ffmpeg, HwDecoder, ShimError};
use wlr_video::hw::protocol::{
    Arguments, Exit, Interface, MAX_OBJECTS, PlaneRecord, RECORD_BYTES, Record,
};

/// Seek preroll before the target, as the CLI decoder's `-ss` (two seconds).
const PREROLL_NS: i128 = 2_000_000_000;

impl From<ShimError> for Exit {
    fn from(error: ShimError) -> Self {
        match error {
            ShimError::Device => Self::Device,
            ShimError::Codec => Self::CodecUnsupported,
            ShimError::Layout => Self::Layout,
            ShimError::Other(_) => Self::Failure,
        }
    }
}

/// Entry of the helper process: decodes stdin and writes to stdout/stderr.
pub(crate) fn main(args: impl Iterator<Item = OsString>) -> i32 {
    let arguments = match Arguments::parse(args) {
        Ok(arguments) => arguments,
        Err(_) => return Exit::Usage as i32,
    };
    match run(&arguments) {
        Ok(()) => 0,
        Err(exit) => exit as i32,
    }
}

fn run(arguments: &Arguments) -> Result<(), Exit> {
    let input = wlr_video::hw::stdin_path().map_err(|_| Exit::Usage)?;
    let ffmpeg = Ffmpeg::load().map_err(|refusals| {
        // `#` lines are comments of the framecrc dialect the owner reads from stderr.
        eprintln!("# wlr-video-hwdec: no supported FFmpeg libraries on this system");
        for refusal in refusals {
            eprintln!("# {refusal}");
        }
        Exit::FfmpegLibraries
    })?;
    let mut output = Output {
        socket: io::stdout(),
        text: io::stderr().lock(),
        published: false,
    };
    let mut refusal = Exit::Usage;
    for &interface in &arguments.interfaces {
        match decode(arguments, ffmpeg, input, interface, &mut output) {
            Err(exit @ (Exit::Device | Exit::CodecUnsupported | Exit::Layout))
                if !output.published =>
            {
                refusal = exit;
            }
            result => return result,
        }
    }
    Err(refusal)
}

/// The owner's side of one helper run.
struct Output<'a> {
    socket: io::Stdout,
    text: io::StderrLock<'a>,
    /// A frame was sent: the interface can no longer change.
    published: bool,
}

/// Decodes the whole input through `interface`.
fn decode(
    arguments: &Arguments,
    ffmpeg: Ffmpeg,
    input: &str,
    interface: Interface,
    output: &mut Output<'_>,
) -> Result<(), Exit> {
    let (mut decoder, info) = HwDecoder::open(
        ffmpeg,
        input,
        wlr_video::hw::FORMATS,
        &arguments.node,
        interface,
        i32::try_from(arguments.max_held).expect("the parsed frame limit fits in i32"),
    )
    .map_err(Exit::from)?;
    let socket = output.socket.as_fd();
    let (num, den) = info.timebase;
    let to_ticks = |ns: i128| ns * i128::from(den) / (i128::from(num) * 1_000_000_000);
    let target = arguments
        .seek_ns
        .map(|ns| i64::try_from(to_ticks(i128::from(ns))).map_err(|_| Exit::Usage))
        .transpose()?;
    if let Some(seek) = arguments.seek_ns {
        let preroll = i64::try_from(to_ticks(i128::from(seek) - PREROLL_NS)).unwrap_or(0);
        if preroll > 0 {
            decoder.seek(preroll).map_err(Exit::from)?;
        }
    }
    let mut releases = Releases::default();
    let mut first_pts = None;
    let mut offset = 0_i64;
    loop {
        releases.drain(socket, &mut decoder, arguments.max_held)?;
        let Some(frame) = decoder.next().map_err(Exit::from)? else {
            match (arguments.loop_ticks, first_pts) {
                (Some(period), Some(first)) => {
                    offset = offset.checked_add(period).ok_or(Exit::Failure)?;
                    decoder.seek(first).map_err(Exit::from)?;
                    continue;
                }
                _ => return Ok(()),
            }
        };
        let id = frame.id();
        let pts = frame.pts();
        if target.is_some_and(|target| pts < target) {
            decoder.release(id);
            continue;
        }
        first_pts.get_or_insert(pts);
        let (width, height) = frame.extent();
        let plane = |index: usize| {
            let (object, offset, pitch) = frame.plane(index);
            PlaneRecord {
                object,
                offset,
                pitch,
            }
        };
        let objects: Vec<BorrowedFd<'_>> = frame.objects().collect();
        let record = Record {
            id,
            width,
            height,
            modifier: frame.modifier(),
            objects: u8::try_from(objects.len()).map_err(|_| Exit::Layout)?,
            format: frame.format().map_err(Exit::from)?,
            planes: [plane(0), plane(1)],
        }
        .encode();
        let duration = frame.duration();
        if !output.published {
            writeln!(
                output.text,
                "#interface 0: {}\n#tb 0: {num}/{den}\n#dimensions 0: {}x{}\n#sar 0: 1/1",
                interface.token(),
                info.width,
                info.height
            )
            .map_err(|_| Exit::Failure)?;
            output.published = true;
        }
        send(socket, &record, &objects)?;
        let shown = pts.checked_add(offset).ok_or(Exit::Failure)?;
        writeln!(
            output.text,
            "0, {shown}, {shown}, {duration}, {RECORD_BYTES}, 0x{:08x}",
            wlr_video::hw::payload_adler32(&record)
        )
        .map_err(|_| Exit::Failure)?;
    }
}

/// Sends one record with its descriptors; the rest of a short write follows
/// without them (they travel with the first byte).
fn send(socket: BorrowedFd<'_>, record: &[u8], objects: &[BorrowedFd<'_>]) -> Result<(), Exit> {
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_OBJECTS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(objects)) {
        return Err(Exit::Layout);
    }
    let sent = sendmsg(
        socket,
        &[io::IoSlice::new(record)],
        &mut control,
        SendFlags::NOSIGNAL,
    )
    .map_err(|_| Exit::Failure)?;
    let mut rest = &record[sent..];
    while !rest.is_empty() {
        let count = rustix::io::write(socket, rest).map_err(|_| Exit::Failure)?;
        rest = &rest[count..];
    }
    Ok(())
}

/// Release ids arriving on the socket, possibly split across reads.
#[derive(Debug, Default)]
struct Releases {
    partial: Vec<u8>,
}

impl Releases {
    /// Applies available releases and waits for space when all slots are held.
    fn drain(
        &mut self,
        socket: BorrowedFd<'_>,
        decoder: &mut HwDecoder,
        max_held: usize,
    ) -> Result<(), Exit> {
        loop {
            let mut fds = [PollFd::new(&socket, PollFlags::IN)];
            let timeout = (decoder.held() < max_held).then_some(rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            });
            match poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return Err(Exit::Failure),
            }
            let mut buffer = [0_u8; 256];
            let count = match rustix::io::read(socket, &mut buffer) {
                Ok(0) => return Err(Exit::Failure), // owner gone
                Ok(count) => count,
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                Err(_) => return Err(Exit::Failure),
            };
            self.partial.extend_from_slice(&buffer[..count]);
            let (ids, remainder) = self.partial.as_chunks::<8>();
            let whole = self.partial.len() - remainder.len();
            for &id in ids {
                decoder.release(u64::from_le_bytes(id));
            }
            self.partial.drain(..whole);
        }
    }
}
