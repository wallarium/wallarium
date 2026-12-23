//! Atomic-size PCM framing for the owned nonblocking Linux pipe.
use crate::{
    WebError,
    cef_ipc::Header,
    cef_pcm::{PcmMailbox, RawPcm},
};
use std::io::{ErrorKind, Write};

/// One raw callback lease plus one reusable <=3904-byte wire packet. The lease
/// remains charged to the original FIFO until every frame is written/recycled.
#[derive(Default)]
pub(crate) struct PcmSender {
    sending: Option<(RawPcm, usize)>,
    wire: Vec<u8>,
    packet_frames: usize,
    generation: u64,
    sequence: u64,
    raw_sequence: u64,
    frames: u64,
}
impl PcmSender {
    pub(crate) fn new() -> Self {
        Self {
            wire: Vec::with_capacity(4096),
            ..Self::default()
        }
    }
    /// At most16 atomic writes; WouldBlock retains the exact packet and lease.
    pub(crate) fn tick(
        &mut self,
        queue: &PcmMailbox,
        output: &mut impl Write,
    ) -> Result<(), WebError> {
        for _ in 0..16 {
            if self.sending.is_none() {
                let Some(block) = queue.pop()? else {
                    return Ok(());
                };
                if block.generation != self.generation {
                    self.generation = block.generation;
                    self.sequence = 0;
                    self.raw_sequence = 0;
                    self.frames = 0;
                }
                if block.sequence != self.raw_sequence
                    || block.timestamp.as_nanos()
                        != crate::audio::pcm_timestamp(self.frames).as_nanos()
                {
                    queue.recycle(block)?;
                    return Err(WebError::Limit("CEF PCM raw callback continuity failure"));
                }
                self.raw_sequence = self
                    .raw_sequence
                    .checked_add(1)
                    .ok_or(WebError::Limit("PCM raw sequence exhausted"))?;
                self.sending = Some((block, 0));
            }
            let (block, offset) = self
                .sending
                .as_ref()
                .ok_or(WebError::Limit("missing PCM lease"))?;
            if !queue.is_current(block) {
                self.clear(queue)?;
                continue;
            }
            if self.wire.is_empty() {
                self.packet_frames =
                    (block.samples.len() / 2 - *offset).min(crate::PCM_CHUNK_FRAMES);
                let payload = self.packet_frames * 8;
                let header = Header {
                    kind: crate::cef_ipc::Kind::Pcm,
                    generation: self.generation,
                    sequence: self.sequence,
                    nanos: crate::audio::pcm_nanos(self.frames)?,
                    width: 48000,
                    height: self.packet_frames as u32,
                    payload: payload as u32,
                };
                self.wire.extend_from_slice(&header.encode());
                for sample in &block.samples[*offset * 2..(*offset + self.packet_frames) * 2] {
                    self.wire.extend_from_slice(&sample.to_le_bytes());
                }
            }
            // The sole writer owns a nonblocking Linux pipe. <=PIPE_BUF4096 bytes
            // are all-or-WouldBlock; header and payload MUST use the same write.
            match output.write(&self.wire) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
                Ok(count) if count != self.wire.len() => {
                    return Err(WebError::Limit("CEF PCM atomic pipe write was short"));
                }
                Ok(_) => {}
            }
            self.frames = self
                .frames
                .checked_add(self.packet_frames as u64)
                .ok_or(WebError::Limit("PCM wire frame position exhausted"))?;
            self.sequence = self
                .sequence
                .checked_add(1)
                .ok_or(WebError::Limit("PCM wire sequence exhausted"))?;
            self.wire.clear();
            let (block, offset) = self
                .sending
                .as_mut()
                .ok_or(WebError::Limit("missing written PCM lease"))?;
            *offset += self.packet_frames;
            if *offset == block.samples.len() / 2 {
                self.clear(queue)?;
            }
        }
        Ok(())
    }
    pub(crate) fn clear(&mut self, queue: &PcmMailbox) -> Result<(), WebError> {
        self.wire.clear();
        if let Some((block, _)) = self.sending.take() {
            queue.recycle(block)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn packets(bytes: &[u8]) -> Vec<Header> {
        let mut remaining = bytes;
        let mut result = Vec::new();
        while !remaining.is_empty() {
            let header = Header::decode(remaining[..64].try_into().expect("complete header"))
                .expect("validated PCM header");
            assert!(header.payload <= 3840, "one header+payload fits PIPE_BUF");
            result.push(header);
            remaining = &remaining[64 + header.payload as usize..];
        }
        result
    }
    #[test]
    fn raw_callback_splits_into_atomic_packets_with_contiguous_sample_timeline() {
        let queue = PcmMailbox::new();
        queue.start(1).expect("start");
        queue
            .push_planar(&[0.125; 1024], &[-0.25; 1024], Duration::ZERO, 1)
            .expect("raw callback")
            .queued();
        let mut sender = PcmSender::new();
        let mut bytes = Vec::new();
        sender.tick(&queue, &mut bytes).expect("framing");
        let headers = packets(&bytes);
        assert_eq!(
            headers.iter().map(|h| h.height).collect::<Vec<_>>(),
            [480, 480, 64]
        );
        for (index, h) in headers.iter().enumerate() {
            assert_eq!(h.sequence, index as u64);
            assert_eq!(h.nanos, index as u64 * 10_000_000);
        }
        let mut offset = 0;
        for h in headers {
            for frame in bytes[offset + 64..offset + 64 + h.payload as usize]
                .as_chunks::<8>()
                .0
            {
                assert_eq!(f32::from_le_bytes(frame[..4].try_into().unwrap()), 0.125);
                assert_eq!(f32::from_le_bytes(frame[4..].try_into().unwrap()), -0.25);
            }
            offset += 64 + h.payload as usize;
        }
        assert!(sender.sending.is_none());
    }
    struct OneThenBlocked {
        bytes: Vec<u8>,
        blocked: bool,
    }
    impl Write for OneThenBlocked {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.blocked {
                return Err(ErrorKind::WouldBlock.into());
            }
            self.bytes.extend_from_slice(bytes);
            self.blocked = true;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn would_block_retains_lease_but_discards_unsent_old_generation_at_atomic_boundary() {
        let queue = PcmMailbox::new();
        queue.start(1).unwrap();
        queue
            .push_planar(&[0.1; 1024], &[0.2; 1024], Duration::ZERO, 1)
            .unwrap()
            .queued();
        let mut sender = PcmSender::new();
        let mut output = OneThenBlocked {
            bytes: Vec::new(),
            blocked: false,
        };
        sender.tick(&queue, &mut output).unwrap();
        queue.start(2).unwrap();
        queue
            .push_planar(&[0.3; 1024], &[0.4; 1024], Duration::ZERO, 2)
            .unwrap()
            .queued();
        let mut rest = Vec::new();
        sender.tick(&queue, &mut rest).unwrap();
        output.bytes.extend(rest);
        let headers = packets(&output.bytes);
        assert_eq!(
            headers.iter().map(|h| h.generation).collect::<Vec<_>>(),
            [1, 2, 2, 2]
        );
        assert_eq!(
            headers.iter().map(|h| h.sequence).collect::<Vec<_>>(),
            [0, 0, 1, 2]
        );
        assert_eq!(headers[1].nanos, 0);
    }
    #[test]
    fn short_atomic_write_is_explicit_error_and_lease_can_be_recycled() {
        let queue = PcmMailbox::new();
        queue.start(1).unwrap();
        queue
            .push_planar(&[0.1; 128], &[0.2; 128], Duration::ZERO, 1)
            .unwrap()
            .queued();
        let mut sender = PcmSender::new();
        let mut short = &mut [0u8; 16][..];
        assert!(sender.tick(&queue, &mut short).is_err());
        sender
            .clear(&queue)
            .expect("lease returned on writer failure");
    }
    #[test]
    fn interrupted_atomic_write_retries_the_same_packet_without_sequence_gap() {
        struct SignalThenWrite {
            bytes: Vec<u8>,
            first: bool,
        }
        impl Write for SignalThenWrite {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.first {
                    self.first = false;
                    return Err(ErrorKind::Interrupted.into());
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let queue = PcmMailbox::new();
        queue.start(1).unwrap();
        queue
            .push_planar(&[0.1; 128], &[0.2; 128], Duration::ZERO, 1)
            .unwrap()
            .queued();
        let mut sender = PcmSender::new();
        let mut output = SignalThenWrite {
            bytes: Vec::new(),
            first: true,
        };
        sender
            .tick(&queue, &mut output)
            .expect("benign signal retries within bounded tick");
        let headers = packets(&output.bytes);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].sequence, 0);
        assert_eq!(headers[0].height, 128);
    }
}
