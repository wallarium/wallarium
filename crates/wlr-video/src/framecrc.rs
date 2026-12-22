//! Parse the small, fixed FFmpeg framecrc protocol without retaining unbounded text.

use std::{collections::VecDeque, time::Duration};

use crate::{VideoError, hw::protocol::Interface};

#[derive(Debug)]
pub(crate) struct Packet {
    pub(crate) pts: i64,
    pub(crate) duration: i64,
    pub(crate) checksum: Option<u32>,
}

#[derive(Debug, Default)]
pub(crate) struct FrameCrc {
    line: Vec<u8>,
    timebase: Option<(u64, u64)>,
    packets: VecDeque<Packet>,
    dimensions: bool,
    sar: bool,
    interface: Option<Interface>,
}

impl FrameCrc {
    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
        width: u32,
        height: u32,
        frame_bytes: usize,
    ) -> Result<(), VideoError> {
        for &byte in bytes {
            if byte != b'\n' {
                if self.line.len() >= 1024 {
                    return Err(VideoError::Limit("frame metadata line"));
                }
                self.line.push(byte);
                continue;
            }
            let text = std::str::from_utf8(&self.line)
                .map_err(|_| VideoError::Protocol("non-UTF8 frame metadata"))?;
            if let Some(value) = text.strip_prefix("#tb 0: ") {
                let (n, d) = value
                    .split_once('/')
                    .ok_or(VideoError::Protocol("invalid timebase"))?;
                let n = n
                    .parse::<u64>()
                    .map_err(|_| VideoError::Protocol("timebase numerator"))?;
                let d = d
                    .parse::<u64>()
                    .map_err(|_| VideoError::Protocol("timebase denominator"))?;
                if n == 0 || d == 0 || n > 1_000_000_000 || d > 1_000_000_000 {
                    return Err(VideoError::Protocol("timebase out of range"));
                }
                self.timebase = Some((n, d));
            } else if let Some(value) = text.strip_prefix("#dimensions 0: ") {
                self.dimensions = value == format!("{width}x{height}");
                if !self.dimensions {
                    return Err(VideoError::Unsupported("dynamic video dimensions"));
                }
            } else if let Some(value) = text.strip_prefix("#sar 0: ") {
                self.sar = value == "1/1" || value == "0/1";
                if !self.sar {
                    return Err(VideoError::Unsupported("non-square video pixels"));
                }
            } else if let Some(value) = text.strip_prefix("#interface 0: ") {
                self.interface = Some(
                    Interface::from_token(value)
                        .ok_or(VideoError::Protocol("unknown decode interface"))?,
                );
            } else if !text.starts_with('#') && !text.is_empty() {
                if !self.dimensions || !self.sar || self.timebase.is_none() {
                    return Err(VideoError::Protocol("packet before frame headers"));
                }
                let values: Vec<&str> = text.split(',').map(str::trim).collect();
                if values.len() != 6 || values[0] != "0" {
                    return Err(VideoError::Protocol("invalid framecrc packet"));
                }
                let integer = |index: usize| {
                    values[index]
                        .parse::<i64>()
                        .map_err(|_| VideoError::Protocol("invalid packet integer"))
                };
                let packet = Packet {
                    pts: integer(2)?,
                    duration: integer(3)?,
                    checksum: values[5]
                        .strip_prefix("0x")
                        .and_then(|value| u32::from_str_radix(value, 16).ok()),
                };
                if packet.duration <= 0 || integer(4)? != frame_bytes as i64 {
                    return Err(VideoError::Protocol("invalid packet duration or size"));
                }
                if self.packets.len() >= 16 {
                    return Err(VideoError::Limit("queued frame metadata"));
                }
                self.packets.push_back(packet);
            }
            self.line.clear();
        }
        Ok(())
    }

    pub(crate) fn pop(&mut self) -> Option<Packet> {
        self.packets.pop_front()
    }

    pub(crate) fn timebase(&self) -> Option<(u64, u64)> {
        self.timebase
    }

    /// How the hardware decode helper reaches the driver; `None` for the CLI decoder.
    pub(crate) fn interface(&self) -> Option<Interface> {
        self.interface
    }

    pub(crate) fn has_packet(&self) -> bool {
        !self.packets.is_empty()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.packets.is_empty() && self.line.is_empty()
    }

    pub(crate) fn signed_time(&self, ticks: i64) -> Result<i64, VideoError> {
        let (n, d) = self
            .timebase
            .ok_or(VideoError::Protocol("missing timebase"))?;
        i64::try_from(i128::from(ticks) * i128::from(n) * 1_000_000_000 / i128::from(d))
            .map_err(|_| VideoError::Limit("source timestamp"))
    }

    pub(crate) fn time(&self, ticks: i64) -> Result<Duration, VideoError> {
        let (numerator, denominator) = self
            .timebase
            .ok_or(VideoError::Protocol("missing timebase"))?;
        let ticks = u64::try_from(ticks)
            .map_err(|_| VideoError::Protocol("negative relative timestamp"))?;
        let nanos =
            u128::from(ticks) * u128::from(numerator) * 1_000_000_000 / u128::from(denominator);
        let nanos = u64::try_from(nanos).map_err(|_| VideoError::Limit("timestamp"))?;
        Ok(Duration::from_nanos(nanos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_vfr_metadata_preserves_timestamps() {
        let mut parser = FrameCrc::default();
        for part in
            b"#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n0, 0, 40, 80, 16, 0x0000\n".chunks(3)
        {
            parser.push(part, 2, 2, 16).unwrap();
        }
        let packet = parser.pop().unwrap();
        assert_eq!(parser.time(packet.pts).unwrap(), Duration::from_millis(40));
        assert_eq!(
            parser.time(packet.duration).unwrap(),
            Duration::from_millis(80)
        );
        assert!(parser.is_empty());
    }

    #[test]
    fn helper_header_names_the_decode_interface() {
        let mut parser = FrameCrc::default();
        assert_eq!(parser.interface(), None);
        parser
            .push(b"#interface 0: vulkan-video\n", 2, 2, 16)
            .unwrap();
        assert_eq!(parser.interface(), Some(Interface::VulkanVideo));
        assert!(parser.push(b"#interface 0: nvdec\n", 2, 2, 16).is_err());
    }

    #[test]
    fn protocol_limits_fail_closed() {
        let mut parser = FrameCrc::default();
        assert!(parser.push(&vec![b'x'; 1025], 2, 2, 16).is_err());
        let mut parser = FrameCrc::default();
        assert!(parser.push(b"0,0,0,1,16,0x00\n", 2, 2, 16).is_err());
        let mut parser = FrameCrc::default();
        assert!(parser.push(b"#tb 0: 1/0\n", 2, 2, 16).is_err());
        let mut parser = FrameCrc::default();
        assert!(
            parser
                .push(b"#dimensions 0: 9999x9999\n", 2, 2, 16)
                .is_err()
        );
    }
}
