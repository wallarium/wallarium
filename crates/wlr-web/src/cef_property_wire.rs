//! Private bounded host-control chunks. Each complete packet fits Linux PIPE_BUF.
use crate::{CefViewId, WebError, cef_properties::MAX_BYTES};

/// Signature, view, version, revision, total, offset, size, zero.
pub(crate) const HEADER: usize = 36;
pub(crate) const PACKET: usize = 4096;
pub(crate) const PAYLOAD: usize = PACKET - HEADER;

#[derive(Debug)]
pub(crate) struct Transfer {
    revision: u64,
    bytes: std::sync::Arc<super::cef_properties::UserProperties>,
    offset: usize,
}
impl Transfer {
    pub fn new(
        revision: u64,
        bytes: std::sync::Arc<super::cef_properties::UserProperties>,
    ) -> Self {
        Self {
            revision,
            bytes,
            offset: 0,
        }
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn packet(&self, view: CefViewId, output: &mut [u8; PACKET]) -> usize {
        let bytes = self.bytes.bytes();
        let size = (bytes.len() - self.offset).min(PAYLOAD);
        output.fill(0);
        output[..4].copy_from_slice(b"WLPR");
        crate::cef_ipc::put_view(output, view);
        output[8..12].copy_from_slice(&2u32.to_le_bytes());
        output[12..20].copy_from_slice(&self.revision.to_le_bytes());
        output[20..24].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        output[24..28].copy_from_slice(&(self.offset as u32).to_le_bytes());
        output[28..32].copy_from_slice(&(size as u32).to_le_bytes());
        output[HEADER..HEADER + size].copy_from_slice(&bytes[self.offset..self.offset + size]);
        HEADER + size
    }
    pub fn sent(&mut self, count: usize) -> bool {
        self.offset += count - HEADER;
        self.offset == self.bytes.bytes().len()
    }
}
/// Declared length of the chunk at the head of `input`, once its header has arrived.
/// A length that prevents framing is a protocol error.
pub(crate) fn packet_bytes(input: &[u8]) -> Result<Option<usize>, WebError> {
    let Some(header) = input.first_chunk::<HEADER>() else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(header[28..32].try_into().expect("fixed header")) as usize;
    if &header[..4] != b"WLPR" || !(1..=PAYLOAD).contains(&size) {
        return Err(WebError::Limit("invalid user property chunk envelope"));
    }
    Ok(Some(HEADER + size))
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub consumed: usize,
    pub complete: Option<(u64, Vec<u8>)>,
}
#[derive(Debug, Default)]
pub(crate) struct Assembly {
    revision: u64,
    total: usize,
    bytes: Vec<u8>,
    complete: u64,
    since: Option<std::time::Duration>,
}
impl Assembly {
    /// None means an incomplete packet, not an accepted out-of-order chunk.
    pub fn push(
        &mut self,
        input: &[u8],
        now: std::time::Duration,
    ) -> Result<Option<Chunk>, WebError> {
        self.check_deadline(now)?;
        let Some(packet) = packet_bytes(input)? else {
            return Ok(None);
        };
        let word = |offset| {
            u32::from_le_bytes(
                input[offset..offset + 4]
                    .try_into()
                    .expect("checked header"),
            )
        };
        let revision = u64::from_le_bytes(input[12..20].try_into().expect("checked header"));
        let total = word(20) as usize;
        let offset = word(24) as usize;
        let size = packet - HEADER;
        if word(8) != 2
            || word(32) != 0
            || revision == 0
            || revision <= self.complete
            || total == 0
            || total > MAX_BYTES
            || offset.checked_add(size).is_none_or(|end| end > total)
        {
            return Err(WebError::Limit("invalid user property chunk envelope"));
        }
        self.since.get_or_insert(now);
        if input.len() < packet {
            return Ok(None);
        }
        if self.bytes.is_empty() {
            if offset != 0 {
                return Err(WebError::Limit("missing first user property chunk"));
            }
            self.revision = revision;
            self.total = total;
            self.bytes = Vec::with_capacity(total);
        }
        if revision != self.revision || total != self.total || offset != self.bytes.len() {
            return Err(WebError::Limit("out-of-order user property chunk"));
        }
        self.bytes.extend_from_slice(&input[HEADER..HEADER + size]);
        let result = if self.bytes.len() == total {
            self.complete = revision;
            self.since = None;
            Some((revision, std::mem::take(&mut self.bytes)))
        } else {
            None
        };
        Ok(Some(Chunk {
            consumed: packet,
            complete: result,
        }))
    }
    pub fn check_deadline(&self, now: std::time::Duration) -> Result<(), WebError> {
        if self
            .since
            .is_some_and(|since| now.saturating_sub(since) > std::time::Duration::from_secs(2))
        {
            return Err(WebError::Limit("user property chunk assembly timeout"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(rev: u64, total: usize, offset: usize, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0; HEADER + data.len()];
        out[..4].copy_from_slice(b"WLPR");
        crate::cef_ipc::put_view(&mut out, CefViewId::FIRST);
        out[8..12].copy_from_slice(&2u32.to_le_bytes());
        out[12..20].copy_from_slice(&rev.to_le_bytes());
        for (pos, value) in [(20, total), (24, offset), (28, data.len())] {
            out[pos..pos + 4].copy_from_slice(&(value as u32).to_le_bytes());
        }
        out[HEADER..].copy_from_slice(data);
        out
    }
    #[test]
    fn partial_order_duplicate_and_complete_are_distinct() {
        let a = packet(1, 6, 0, b"abc");
        let b = packet(1, 6, 3, b"def");
        let mut input = Assembly::default();
        for end in 0..a.len() {
            assert!(
                input
                    .push(&a[..end], std::time::Duration::ZERO)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            input.push(&a, std::time::Duration::ZERO).unwrap(),
            Some(Chunk {
                consumed: a.len(),
                complete: None
            })
        );
        assert!(input.push(&a, std::time::Duration::ZERO).is_err());
        assert!(
            input
                .push(&packet(2, 6, 3, b"def"), std::time::Duration::ZERO)
                .is_err()
        );
        assert_eq!(
            input.push(&b, std::time::Duration::ZERO).unwrap(),
            Some(Chunk {
                consumed: b.len(),
                complete: Some((1, b"abcdef".to_vec()))
            })
        );
        assert!(input.push(&a, std::time::Duration::ZERO).is_err());
        assert!(
            input
                .push(&packet(2, 3, 1, b"ab"), std::time::Duration::ZERO)
                .is_err()
        );
        assert_eq!(
            input
                .push(&packet(2, 2, 0, b"{}"), std::time::Duration::ZERO)
                .unwrap()
                .unwrap()
                .complete,
            Some((2, b"{}".to_vec()))
        );
    }
    #[test]
    fn envelope_budget_checked_before_allocation() {
        for invalid in [
            packet(0, 2, 0, b"{}"),
            packet(1, MAX_BYTES + 1, 0, b"{}"),
            packet(1, 2, 0, b"abc"),
            packet(1, 0, 0, b""),
        ] {
            assert!(
                Assembly::default()
                    .push(&invalid, std::time::Duration::ZERO)
                    .is_err()
            );
        }
        let mut invalid = packet(1, 2, 0, b"{}");
        invalid[HEADER - 1] = 1;
        assert!(
            Assembly::default()
                .push(&invalid, std::time::Duration::ZERO)
                .is_err()
        );
        assert!(
            Assembly::default()
                .push(
                    &packet(1, PAYLOAD + 1, 0, &vec![0; PAYLOAD + 1]),
                    std::time::Duration::ZERO
                )
                .is_err()
        );
    }
    #[test]
    fn partial_body_and_missing_final_chunk_have_independent_deadline() {
        let first = packet(1, 6, 0, b"abc");
        let mut assembly = Assembly::default();
        assert!(
            assembly
                .push(&first[..HEADER + 1], std::time::Duration::ZERO)
                .unwrap()
                .is_none()
        );
        assert!(
            assembly
                .check_deadline(std::time::Duration::from_secs(2))
                .is_ok()
        );
        assert!(
            assembly
                .push(&first, std::time::Duration::from_millis(2001))
                .is_err()
        );
        let mut assembly = Assembly::default();
        assembly.push(&first, std::time::Duration::ZERO).unwrap();
        assert!(
            assembly
                .check_deadline(std::time::Duration::from_millis(2001))
                .is_err()
        );
    }
}
