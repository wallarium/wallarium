//! Newline-delimited JSON frames with a size bound.
//!
//! A frame is one JSON object followed by `\n`; its JSON is shorter than
//! [`MAX_FRAME_BYTES`]. The writer emits the newline last, and the reader only
//! decodes bytes that end with a newline: a frame cut short by a disconnect is
//! reported as [`FrameError::Incomplete`] and never executed.
//!
//! # Examples
//!
//! ```
//! use wlr_control::framing::{FrameReader, write_frame};
//! use wlr_control::protocol::{ClientFrame, Request};
//!
//! # fn main() -> Result<(), wlr_control::framing::FrameError> {
//! let mut wire = Vec::new();
//! write_frame(&mut wire, &ClientFrame::Request { id: 1, request: Request::Status {} })?;
//! let mut reader = FrameReader::new(wire.as_slice());
//! let frame: Option<ClientFrame> = reader.read()?;
//! assert!(matches!(frame, Some(ClientFrame::Request { id: 1, .. })));
//! assert!(reader.read::<ClientFrame>()?.is_none()); // clean end of stream
//! # Ok(())
//! # }
//! ```

use std::io::{self, Read, Write};

use serde::{Serialize, de::DeserializeOwned};

/// Exclusive bound on the JSON bytes of one frame (1 MiB), excluding the `\n`.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

/// Bound on an `accept` frame read by the manager.
pub const MAX_ACCEPT_FRAME_BYTES: usize = 4096;

/// Bytes requested from the underlying reader per read call.
const READ_CHUNK: usize = 8192;

/// Why a frame could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The underlying stream failed or timed out; a partial frame stays buffered.
    #[error("control socket I/O failed")]
    Io(#[from] io::Error),
    /// The frame is at least `limit` bytes long.
    #[error("control frame exceeds {limit} bytes")]
    TooLarge {
        /// The violated bound.
        limit: usize,
    },
    /// The stream ended inside a frame; the partial frame was not decoded.
    #[error("control stream ended inside a frame ({buffered} bytes without newline)")]
    Incomplete {
        /// Bytes received without the terminating newline.
        buffered: usize,
    },
    /// The value could not be serialized.
    #[error("encoding control frame")]
    Encode(#[source] serde_json::Error),
    /// The frame is not valid JSON for the expected type.
    #[error("decoding control frame")]
    Decode(#[source] serde_json::Error),
}

/// Serializes `value` as one frame, including the trailing `\n`.
///
/// # Errors
///
/// [`FrameError::Encode`] if serialization fails, [`FrameError::TooLarge`] if the
/// JSON is [`MAX_FRAME_BYTES`] or longer.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let mut bytes = serde_json::to_vec(value).map_err(FrameError::Encode)?;
    if bytes.len() >= MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            limit: MAX_FRAME_BYTES,
        });
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// Writes `value` as one frame; the `\n` is the last byte written.
///
/// # Errors
///
/// Encoding errors as in [`encode_frame`], and [`FrameError::Io`] if the write
/// fails. A failed write never delivered a complete frame unless the error
/// came after the final byte, which the caller cannot distinguish.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<(), FrameError> {
    let bytes = encode_frame(value)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Reads frames from a byte stream, keeping bytes that follow a frame for the next call.
///
/// The reader may read past the end of a frame, so the same `FrameReader`
/// must be used for every frame of a connection. Timeouts of the underlying
/// stream surface as [`FrameError::Io`] and leave the partial frame buffered,
/// so a later call can resume it.
#[derive(Debug)]
pub struct FrameReader<R> {
    reader: R,
    buffer: Vec<u8>,
    /// Bytes of `buffer` already searched for a newline.
    scanned: usize,
    limit: usize,
}

impl<R: Read> FrameReader<R> {
    /// A reader bounded by [`MAX_FRAME_BYTES`].
    pub fn new(reader: R) -> Self {
        Self::with_limit(reader, MAX_FRAME_BYTES)
    }

    /// A reader whose frames must be shorter than `limit` bytes.
    pub fn with_limit(reader: R, limit: usize) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            scanned: 0,
            limit,
        }
    }

    /// Changes the frame bound for subsequent frames (e.g. [`MAX_ACCEPT_FRAME_BYTES`]).
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    /// The next frame's bytes without the `\n`, or `None` at a clean end of stream.
    ///
    /// # Errors
    ///
    /// [`FrameError::TooLarge`] when no newline appears within the bound,
    /// [`FrameError::Incomplete`] when the stream ends inside a frame, and
    /// [`FrameError::Io`] on read failure (`Interrupted` is retried).
    pub fn read_raw(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        loop {
            if let Some(offset) = self.buffer[self.scanned..]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let end = self.scanned + offset;
                if end >= self.limit {
                    return Err(FrameError::TooLarge { limit: self.limit });
                }
                let mut frame: Vec<u8> = self.buffer.drain(..=end).collect();
                frame.pop();
                self.scanned = 0;
                return Ok(Some(frame));
            }
            self.scanned = self.buffer.len();
            if self.buffer.len() >= self.limit {
                return Err(FrameError::TooLarge { limit: self.limit });
            }
            let mut chunk = [0_u8; READ_CHUNK];
            match self.reader.read(&mut chunk) {
                Ok(0) if self.buffer.is_empty() => return Ok(None),
                Ok(0) => {
                    return Err(FrameError::Incomplete {
                        buffered: self.buffer.len(),
                    });
                }
                Ok(count) => self.buffer.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(FrameError::Io(error)),
            }
        }
    }

    /// The next frame decoded as `T`, or `None` at a clean end of stream.
    ///
    /// # Errors
    ///
    /// As [`FrameReader::read_raw`], plus [`FrameError::Decode`] for invalid JSON
    /// or a schema violation.
    pub fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, FrameError> {
        self.read_raw()?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(FrameError::Decode))
            .transpose()
    }

    /// Whether bytes of an unfinished or unread frame are buffered.
    pub fn has_buffered(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// The underlying reader.
    pub fn get_ref(&self) -> &R {
        &self.reader
    }

    /// The underlying reader, mutably (e.g. to write replies on a socket).
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.reader
    }
}
