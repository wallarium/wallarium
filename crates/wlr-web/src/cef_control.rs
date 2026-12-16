//! Fixed latest-unsent priority controls, never a general command queue.
use crate::{
    WebError, audio::SPECTRUM_CONTROL_BYTES, cef_activity::CONTROL_BYTES as ACTIVITY_BYTES,
    cef_ipc::VIEWPORT_BYTES,
};
use std::fs::File;
use std::io::{ErrorKind, Write};
#[derive(Debug, Default)]
pub(crate) struct Priority {
    viewport: Option<[u8; VIEWPORT_BYTES]>,
    activity: Option<[u8; ACTIVITY_BYTES]>,
    spectrum: Option<[u8; SPECTRUM_CONTROL_BYTES]>,
}
impl Priority {
    pub fn activity(&mut self, message: [u8; ACTIVITY_BYTES]) {
        self.activity = Some(message);
    }
    pub fn viewport(&mut self, message: [u8; VIEWPORT_BYTES]) {
        self.viewport = Some(message);
    }
    pub fn spectrum(&mut self, message: [u8; SPECTRUM_CONTROL_BYTES]) {
        self.spectrum = Some(message);
    }
    pub fn pending(&self) -> bool {
        self.activity.is_some() || self.viewport.is_some() || self.spectrum.is_some()
    }
    /// False retains exact required controls after kernel backpressure/signals.
    /// A sample/property packet must not overtake these pending state controls.
    pub fn flush(&mut self, pipe: &mut File) -> Result<bool, WebError> {
        if let Some(activity) = &self.activity {
            if !atomic(pipe, activity)? {
                return Ok(false);
            }
            self.activity = None;
        }
        if let Some(viewport) = &self.viewport {
            if !atomic(pipe, viewport)? {
                return Ok(false);
            }
            self.viewport = None;
        }
        if let Some(spectrum) = &self.spectrum {
            if !atomic(pipe, spectrum)? {
                return Ok(false);
            }
            self.spectrum = None;
        }
        Ok(true)
    }
}
fn atomic(pipe: &mut File, bytes: &[u8]) -> Result<bool, WebError> {
    match pipe.write(bytes) {
        Ok(count) if count == bytes.len() => Ok(true),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
        _ => Err(WebError::Limit("partial atomic priority control")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::time::Duration;
    #[test]
    fn property_filled_kernel_pipe_retains_latest_required_controls_and_flushes_before_data() {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut reader = File::from(OwnedFd::from(reader));
        let mut writer = File::from(OwnedFd::from(writer));
        for file in [&reader, &writer] {
            let flags = rustix::fs::fcntl_getfl(file).unwrap();
            rustix::fs::fcntl_setfl(file, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        }
        // An actual valid property envelope, repeated only to fill the real kernel
        // pipe. No helper is launched; capacity is discovered by WouldBlock.
        let mut property = [0u8; crate::cef_property_wire::PACKET];
        property[..4].copy_from_slice(b"WLPR");
        crate::cef_ipc::put_view(&mut property, crate::CefViewId::FIRST);
        property[8..12].copy_from_slice(&2u32.to_le_bytes());
        property[12..20].copy_from_slice(&1u64.to_le_bytes());
        property[20..24].copy_from_slice(&(crate::cef_property_wire::PAYLOAD as u32).to_le_bytes());
        property[28..32].copy_from_slice(&(crate::cef_property_wire::PAYLOAD as u32).to_le_bytes());
        property[crate::cef_property_wire::HEADER..].fill(b' ');
        property[crate::cef_property_wire::HEADER..crate::cef_property_wire::HEADER + 2]
            .copy_from_slice(b"{}");
        let mut filled = 0;
        while atomic(&mut writer, &property).unwrap() {
            filled += property.len();
            assert!(filled <= 2 * 1024 * 1024, "bounded Linux pipe fixture");
        }
        assert!(filled >= property.len());
        let view = crate::CefViewport::new([321, 211], 150).unwrap();
        let old = crate::cef_ipc::viewport_control(crate::CefViewId::FIRST, view, 2);
        let latest = crate::cef_ipc::viewport_control(crate::CefViewId::FIRST, view, 3);
        let pause = crate::audio::spectrum_control(
            &[0.0; 128],
            7,
            Duration::ZERO,
            crate::AudioState::Paused,
            false,
        );
        let running = crate::audio::spectrum_control(
            &[0.0; 128],
            8,
            Duration::ZERO,
            crate::AudioState::Running,
            false,
        );
        let mut controls = Priority::default();
        controls.viewport(old);
        controls.spectrum(pause);
        assert!(!controls.flush(&mut writer).unwrap());
        controls.viewport(latest);
        controls.spectrum(running);
        assert!(controls.pending());
        assert!(!controls.flush(&mut writer).unwrap());
        let mut consumed = 0;
        let mut data = [0; 4096];
        loop {
            match reader.read(&mut data) {
                Ok(n) if n > 0 => consumed += n,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                other => panic!("drain {other:?}"),
            }
        }
        assert_eq!(consumed, filled);
        assert!(controls.flush(&mut writer).unwrap());
        assert!(!controls.pending());
        let mut output = Vec::new();
        if !atomic(&mut writer, &property).unwrap() {
            // A valid one-page Linux pipe cannot hold priority+4096 together.
            // Drain already-written priority controls, then retry the same packet.
            loop {
                match reader.read(&mut data) {
                    Ok(n) if n > 0 => output.extend_from_slice(&data[..n]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    other => panic!("priority drain {other:?}"),
                }
            }
            assert!(atomic(&mut writer, &property).unwrap());
        }
        loop {
            match reader.read(&mut data) {
                Ok(n) if n > 0 => output.extend_from_slice(&data[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                other => panic!("read {other:?}"),
            }
        }
        assert_eq!(&output[..VIEWPORT_BYTES], &latest);
        assert_eq!(
            &output[VIEWPORT_BYTES..VIEWPORT_BYTES + SPECTRUM_CONTROL_BYTES],
            &running
        );
        assert_eq!(
            &output[VIEWPORT_BYTES + SPECTRUM_CONTROL_BYTES..],
            &property
        );
    }
}
