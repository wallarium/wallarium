//! Host controls that must reach the helper before any other message: view
//! lifecycle commands in their order, then the latest unsent state of each view
//! and of the instance.
use crate::{
    CefViewId, WebError,
    audio::SPECTRUM_CONTROL_BYTES,
    cef_activity::CONTROL_BYTES as ACTIVITY_BYTES,
    cef_ipc::{
        CLOSE_VIEW_BYTES, CREATE_VIEW_BYTES, FRAME_RATE_BYTES, MAX_VIEWS, SOUND_VIEW_BYTES,
        VIEWPORT_BYTES,
    },
};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{ErrorKind, Write};

/// A `WLVC`, `WLSV` or `WLVX`, sent in the order the host issued them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Create([u8; CREATE_VIEW_BYTES]),
    Sound([u8; SOUND_VIEW_BYTES]),
    Close([u8; CLOSE_VIEW_BYTES]),
}
impl Lifecycle {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Create(bytes) => bytes,
            Self::Sound(bytes) => bytes,
            Self::Close(bytes) => bytes,
        }
    }
}

/// Unsent lifecycle commands at most: each view holding a place is created once and
/// closed once, and its close may first move the sound away from it.
const LIFECYCLE_COMMANDS: usize = 3 * MAX_VIEWS;

/// The latest unsent viewport and activity of one view.
#[derive(Debug)]
struct ViewSlots {
    view: CefViewId,
    viewport: Option<[u8; VIEWPORT_BYTES]>,
    activity: Option<[u8; ACTIVITY_BYTES]>,
}

/// Unsent lifecycle commands (each view is created and closed at most once, its
/// close preceded by at most one `WLSV`, and at most [`MAX_VIEWS`] views hold
/// places, so at most [`LIFECYCLE_COMMANDS`] wait), the slots of each open view and
/// the instance's spectrum state, paint rate and wish for another GPU process.
#[derive(Debug)]
pub(crate) struct Priority {
    lifecycle: VecDeque<Lifecycle>,
    views: Vec<ViewSlots>,
    spectrum: Option<[u8; SPECTRUM_CONTROL_BYTES]>,
    frame_rate: Option<[u8; FRAME_RATE_BYTES]>,
    restart_gpu: bool,
}
impl Default for Priority {
    fn default() -> Self {
        Self {
            lifecycle: VecDeque::with_capacity(LIFECYCLE_COMMANDS),
            views: Vec::with_capacity(MAX_VIEWS),
            spectrum: None,
            frame_rate: None,
            restart_gpu: false,
        }
    }
}
impl Priority {
    /// Queues the `WLVC` of a new view; its later controls wait behind it.
    pub fn create(&mut self, message: [u8; CREATE_VIEW_BYTES]) -> Result<(), WebError> {
        self.room(1)?;
        self.lifecycle.push_back(Lifecycle::Create(message));
        Ok(())
    }
    /// Drops the unsent slots of `view` and queues its `WLVX`, after the `WLSV`
    /// `sound` that moves the sound away from it; both or neither are queued.
    pub fn close(
        &mut self,
        view: CefViewId,
        sound: Option<[u8; SOUND_VIEW_BYTES]>,
        message: [u8; CLOSE_VIEW_BYTES],
    ) -> Result<(), WebError> {
        self.room(1 + usize::from(sound.is_some()))?;
        self.lifecycle.extend(sound.map(Lifecycle::Sound));
        self.lifecycle.push_back(Lifecycle::Close(message));
        self.views.retain(|slots| slots.view != view);
        Ok(())
    }
    fn room(&self, commands: usize) -> Result<(), WebError> {
        if self.lifecycle.len() + commands > LIFECYCLE_COMMANDS {
            return Err(WebError::Limit(
                "unsent CEF view lifecycle commands exceed the view limit",
            ));
        }
        Ok(())
    }
    pub fn activity(
        &mut self,
        view: CefViewId,
        message: [u8; ACTIVITY_BYTES],
    ) -> Result<(), WebError> {
        self.slots(view)?.activity = Some(message);
        Ok(())
    }
    pub fn viewport(
        &mut self,
        view: CefViewId,
        message: [u8; VIEWPORT_BYTES],
    ) -> Result<(), WebError> {
        self.slots(view)?.viewport = Some(message);
        Ok(())
    }
    pub fn spectrum(&mut self, message: [u8; SPECTRUM_CONTROL_BYTES]) {
        self.spectrum = Some(message);
    }
    pub fn frame_rate(&mut self, message: [u8; FRAME_RATE_BYTES]) {
        self.frame_rate = Some(message);
    }
    pub fn restart_gpu(&mut self) {
        self.restart_gpu = true;
    }
    fn slots(&mut self, view: CefViewId) -> Result<&mut ViewSlots, WebError> {
        let at = match self.views.iter().position(|slots| slots.view == view) {
            Some(at) => at,
            None if self.views.len() == MAX_VIEWS => {
                return Err(WebError::Limit(
                    "CEF controls for more views than the view limit",
                ));
            }
            None => {
                self.views.push(ViewSlots {
                    view,
                    viewport: None,
                    activity: None,
                });
                self.views.len() - 1
            }
        };
        Ok(&mut self.views[at])
    }
    pub fn pending(&self) -> bool {
        !self.lifecycle.is_empty()
            || self
                .views
                .iter()
                .any(|slots| slots.activity.is_some() || slots.viewport.is_some())
            || self.spectrum.is_some()
            || self.frame_rate.is_some()
            || self.restart_gpu
    }
    /// False retains exact required controls after kernel backpressure/signals.
    /// A sample/property packet must not overtake these pending state controls,
    /// and no control of a view overtakes the lifecycle command before it.
    pub fn flush(&mut self, pipe: &mut File) -> Result<bool, WebError> {
        while let Some(command) = self.lifecycle.front() {
            if !atomic(pipe, command.bytes())? {
                return Ok(false);
            }
            self.lifecycle.pop_front();
        }
        for slots in &mut self.views {
            if let Some(activity) = &slots.activity {
                if !atomic(pipe, activity)? {
                    return Ok(false);
                }
                slots.activity = None;
            }
            if let Some(viewport) = &slots.viewport {
                if !atomic(pipe, viewport)? {
                    return Ok(false);
                }
                slots.viewport = None;
            }
        }
        if let Some(spectrum) = &self.spectrum {
            if !atomic(pipe, spectrum)? {
                return Ok(false);
            }
            self.spectrum = None;
        }
        if let Some(frame_rate) = &self.frame_rate {
            if !atomic(pipe, frame_rate)? {
                return Ok(false);
            }
            self.frame_rate = None;
        }
        if self.restart_gpu {
            if !atomic(pipe, &crate::cef_ipc::restart_gpu())? {
                return Ok(false);
            }
            self.restart_gpu = false;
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
        controls.viewport(crate::CefViewId::FIRST, old).unwrap();
        controls.spectrum(pause);
        assert!(!controls.flush(&mut writer).unwrap());
        controls.viewport(crate::CefViewId::FIRST, latest).unwrap();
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

    fn nonblocking_pipe() -> (File, File) {
        let (reader, writer) = std::io::pipe().unwrap();
        let reader = File::from(OwnedFd::from(reader));
        let writer = File::from(OwnedFd::from(writer));
        for file in [&reader, &writer] {
            let flags = rustix::fs::fcntl_getfl(file).unwrap();
            rustix::fs::fcntl_setfl(file, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        }
        (reader, writer)
    }

    fn read_all(reader: &mut File) -> Vec<u8> {
        let mut output = Vec::new();
        let mut data = [0; 4096];
        loop {
            match reader.read(&mut data) {
                Ok(n) if n > 0 => output.extend_from_slice(&data[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                other => panic!("read {other:?}"),
            }
        }
        output
    }

    /// A view's `WLVC` reaches the helper before its first `WLVP`, even when the
    /// viewport slot was filled first; a closed view's unsent slots never leave.
    #[test]
    fn lifecycle_commands_flush_before_view_slots() {
        let (mut reader, mut writer) = nonblocking_pipe();
        let first = crate::CefViewId::FIRST;
        let second = first.next().unwrap();
        let third = second.next().unwrap();
        let viewport = crate::CefViewport::new([256, 160], 180).unwrap();
        let resize_first = crate::cef_ipc::viewport_control(first, viewport, 2);
        let create = |view| {
            crate::cef_ipc::CreateView {
                view,
                viewport,
                generation: 1,
                properties: 0,
                startup_deadline: Duration::from_secs(1),
            }
            .encode()
        };
        let mut controls = Priority::default();
        controls.viewport(first, resize_first).unwrap();
        controls.create(create(second)).unwrap();
        let resize_second = crate::cef_ipc::viewport_control(second, viewport, 2);
        controls.viewport(second, resize_second).unwrap();
        controls.create(create(third)).unwrap();
        controls
            .viewport(third, crate::cef_ipc::viewport_control(third, viewport, 2))
            .unwrap();
        let close_third = crate::cef_ipc::close_view(third);
        controls.close(third, None, close_third).unwrap();
        assert!(controls.flush(&mut writer).unwrap());
        assert!(!controls.pending());
        let expected = [
            &create(second)[..],
            &create(third),
            &close_third,
            &resize_first,
            &resize_second,
        ]
        .concat();
        assert_eq!(read_all(&mut reader), expected);
    }

    /// Only the latest unsent paint rate leaves, after the `WLVC` queued with it.
    #[test]
    fn latest_frame_rate_follows_lifecycle_commands() {
        let (mut reader, mut writer) = nonblocking_pipe();
        let create = crate::cef_ipc::CreateView {
            view: crate::CefViewId::FIRST.next().unwrap(),
            viewport: crate::CefViewport::new([256, 160], 180).unwrap(),
            generation: 1,
            properties: 0,
            startup_deadline: Duration::from_secs(1),
        }
        .encode();
        let mut controls = Priority::default();
        controls.frame_rate(crate::cef_ipc::frame_rate(180));
        controls.frame_rate(crate::cef_ipc::frame_rate(60));
        controls.create(create).unwrap();
        controls.restart_gpu();
        assert!(controls.pending());
        assert!(controls.flush(&mut writer).unwrap());
        assert!(!controls.pending());
        let expected = [
            &create[..],
            &crate::cef_ipc::frame_rate(60),
            &crate::cef_ipc::restart_gpu(),
        ]
        .concat();
        assert_eq!(read_all(&mut reader), expected);
    }

    /// A `WLSV` keeps its place among `WLVC` and `WLVX`: it goes right before the
    /// close it was queued with, after the commands queued earlier, and before every
    /// view slot; a full queue takes neither command of a close.
    #[test]
    fn sound_move_keeps_its_order_with_lifecycle_commands() {
        let (mut reader, mut writer) = nonblocking_pipe();
        let first = crate::CefViewId::FIRST;
        let second = first.next().unwrap();
        let third = second.next().unwrap();
        let viewport = crate::CefViewport::new([256, 160], 180).unwrap();
        let create = |view| {
            crate::cef_ipc::CreateView {
                view,
                viewport,
                generation: 1,
                properties: 0,
                startup_deadline: Duration::from_secs(1),
            }
            .encode()
        };
        let mut controls = Priority::default();
        controls.create(create(second)).unwrap();
        let resize_second = crate::cef_ipc::viewport_control(second, viewport, 2);
        controls.viewport(second, resize_second).unwrap();
        let sound_second = crate::cef_ipc::sound_view(second);
        let close_first = crate::cef_ipc::close_view(first);
        controls
            .close(first, Some(sound_second), close_first)
            .unwrap();
        controls.create(create(third)).unwrap();
        let sound_third = crate::cef_ipc::sound_view(third);
        let close_second = crate::cef_ipc::close_view(second);
        controls
            .close(second, Some(sound_third), close_second)
            .unwrap();
        assert!(controls.flush(&mut writer).unwrap());
        let expected = [
            &create(second)[..],
            &sound_second,
            &close_first,
            &create(third),
            &sound_third,
            &close_second,
        ]
        .concat();
        assert_eq!(
            read_all(&mut reader),
            expected,
            "a closed view's slots never leave"
        );

        let mut full = Priority::default();
        for _ in 0..LIFECYCLE_COMMANDS - 1 {
            full.create(create(second)).unwrap();
        }
        assert!(
            full.close(first, Some(sound_second), close_first).is_err(),
            "no room for both commands"
        );
        assert_eq!(full.lifecycle.len(), LIFECYCLE_COMMANDS - 1);
        full.close(first, None, close_first).unwrap();
        assert!(full.create(create(third)).is_err());
    }
}
