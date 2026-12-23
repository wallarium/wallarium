//! One owned regular-file body, whole or a range, with one reusable chunk and no full-resource buffer.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;

use crate::WebError;

/// Maximum bytes read or written by one stream step.
pub(crate) const STREAM_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) struct StreamBody {
    file: File,
    offset: u64,
    length: u64,
    read: u64,
    sent: u64,
    buffer: Box<[u8; STREAM_CHUNK]>,
    start: usize,
    end: usize,
}
impl StreamBody {
    pub(super) fn new(file: File, offset: u64, length: u64) -> Self {
        Self {
            file,
            offset,
            length,
            read: 0,
            sent: 0,
            buffer: Box::new([0; STREAM_CHUNK]),
            start: 0,
            end: 0,
        }
    }
    pub(crate) fn length(&self) -> u64 {
        self.length
    }
    /// Bytes already accepted by the socket.
    pub(crate) fn sent(&self) -> u64 {
        self.sent
    }
    #[cfg(test)]
    pub(crate) fn progress(&self) -> (u64, u64, usize) {
        (self.read, self.sent, self.end - self.start)
    }
    /// At most one chunk-sized read and one write. WouldBlock/Interrupted retain
    /// exactly the unsent bytes; the caller owns the absolute connection deadline.
    pub(crate) fn write_next(&mut self, sink: &mut impl Write) -> Result<bool, WebError> {
        if self.sent == self.length {
            return Ok(true);
        }
        if self.start == self.end {
            // One chunk fits in usize on every target.
            let count = (self.length - self.read).min(STREAM_CHUNK as u64) as usize;
            match self
                .file
                .read_at(&mut self.buffer[..count], self.offset + self.read)
            {
                Ok(0) => return Err(WebError::Asset("asset stream body truncated".into())),
                Ok(count) => {
                    self.read += count as u64;
                    self.start = 0;
                    self.end = count;
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    return Ok(false);
                }
                Err(error) => {
                    return Err(WebError::Asset(format!(
                        "asset stream read failed: {error}"
                    )));
                }
            }
        }
        match sink.write(&self.buffer[self.start..self.end]) {
            Ok(0) => {
                return Err(WebError::Browser(
                    "asset stream socket write returned zero".into(),
                ));
            }
            Ok(count) => {
                self.start += count;
                self.sent += count as u64;
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(self.sent == self.length)
    }
}

#[cfg(test)]
#[path = "cef_script_body_tests.rs"]
mod tests;
