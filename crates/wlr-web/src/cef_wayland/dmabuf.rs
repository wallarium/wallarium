use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;

use rustix::fs::{self, MemfdFlags, SealFlags};
use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1 as buffer_params, zwp_linux_dmabuf_feedback_v1 as feedback,
    zwp_linux_dmabuf_v1 as dmabuf,
};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::{DisplayHandle, Resource};

use super::{State, StubClient, reserve_object};
use crate::cef_gpu_frames::FrameModifiers;

// DRM fourcc codes, distinct from the wl_shm format enum values.
const FORMATS: [u32; 2] = [u32::from_le_bytes(*b"AR24"), u32::from_le_bytes(*b"XR24")];
const FORMAT_ENTRY_BYTES: u32 = 16;
const MAX_PLANES: usize = 4;

/// The layouts the display admits: every format with each of the modifiers both
/// GPUs of the frame path share.
pub(super) struct Feedback {
    device: Vec<u8>,
    modifiers: FrameModifiers,
    table: File,
}

impl Feedback {
    pub(super) fn new(device: Vec<u8>, modifiers: FrameModifiers) -> io::Result<Self> {
        let mut table = File::from(fs::memfd_create(
            "wlr-wayland-dmabuf",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        for format in FORMATS {
            for modifier in modifiers.iter() {
                table.write_all(&format.to_ne_bytes())?;
                table.write_all(&[0; 4])?;
                table.write_all(&modifier.to_ne_bytes())?;
            }
        }
        fs::fcntl_add_seals(
            &table,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        )?;
        Ok(Self {
            device,
            modifiers,
            table,
        })
    }

    fn send(&self, feedback: &feedback::ZwpLinuxDmabufFeedbackV1) {
        // At most MAX_MODIFIERS entries of each format, so the indices fit in u16.
        let entries = (FORMATS.len() * self.modifiers.iter().count()) as u16;
        feedback.format_table(self.table.as_fd(), u32::from(entries) * FORMAT_ENTRY_BYTES);
        feedback.main_device(self.device.clone());
        feedback.tranche_target_device(self.device.clone());
        feedback.tranche_formats((0..entries).flat_map(u16::to_ne_bytes).collect());
        feedback.tranche_flags(feedback::TrancheFlags::empty());
        feedback.tranche_done();
        feedback.done();
    }
}

#[derive(Default)]
pub(super) struct Params {
    planes: [bool; MAX_PLANES],
    used: bool,
}

impl Params {
    fn add(&mut self, plane_idx: u32, admitted: bool) -> Result<(), buffer_params::Error> {
        if self.used {
            return Err(buffer_params::Error::AlreadyUsed);
        }
        if !admitted {
            return Err(buffer_params::Error::InvalidFormat);
        }
        let Some(plane) = self.planes.get_mut(plane_idx as usize) else {
            return Err(buffer_params::Error::PlaneIdx);
        };
        if *plane {
            return Err(buffer_params::Error::PlaneSet);
        }
        *plane = true;
        Ok(())
    }

    fn create(&mut self, width: i32, height: i32) -> Result<(), buffer_params::Error> {
        if self.used {
            return Err(buffer_params::Error::AlreadyUsed);
        }
        if width <= 0 || height <= 0 {
            return Err(buffer_params::Error::InvalidDimensions);
        }
        let count = self.planes.iter().take_while(|&&present| present).count();
        if count == 0 || self.planes[count..].contains(&true) {
            return Err(buffer_params::Error::Incomplete);
        }
        self.used = true;
        Ok(())
    }
}

pub(super) fn register(handle: &DisplayHandle) {
    handle.create_global::<State, dmabuf::ZwpLinuxDmabufV1, _>(4, ());
}

global!(dmabuf::ZwpLinuxDmabufV1, |state, dmabuf| {
    if dmabuf.version() < 4 {
        for format in FORMATS {
            dmabuf.format(format);
            if dmabuf.version() >= 3 {
                for modifier in state.feedback.modifiers.iter() {
                    dmabuf.modifier(format, (modifier >> 32) as u32, modifier as u32);
                }
            }
        }
    }
});

dispatch!(
    dmabuf::ZwpLinuxDmabufV1,
    (),
    |state, _client, _dmabuf, request, _data, _handle, init| {
        match request {
            dmabuf::Request::GetDefaultFeedback { id }
            | dmabuf::Request::GetSurfaceFeedback { id, .. } => {
                let feedback = init.init(id, ());
                state.feedback.send(&feedback);
            }
            dmabuf::Request::CreateParams { params_id } => {
                let params = init.init(params_id, ());
                state.params.insert(params.id(), Params::default());
            }
            _ => {}
        }
    },
);

dispatch!(
    buffer_params::ZwpLinuxBufferParamsV1,
    (),
    |state, client, resource, request, _data, handle, init| {
        let Some(params) = state.params.get_mut(&resource.id()) else {
            resource.post_error(buffer_params::Error::Incomplete, "missing DMA-BUF params");
            return;
        };
        let result = match request {
            // Track the indices for validation and let the received fd close.
            buffer_params::Request::Add {
                plane_idx,
                modifier_hi,
                modifier_lo,
                ..
            } => params.add(
                plane_idx,
                state
                    .feedback
                    .modifiers
                    .admits((u64::from(modifier_hi) << 32) | u64::from(modifier_lo)),
            ),
            buffer_params::Request::Create {
                width,
                height,
                format,
                ..
            } => params.create(width, height).map(|()| {
                if !FORMATS.contains(&format) {
                    resource.failed();
                    return;
                }
                if !reserve_object(client, handle) {
                    return;
                }
                match client.create_resource::<WlBuffer, _, State>(handle, 1, ()) {
                    Ok(buffer) => resource.created(&buffer),
                    Err(_) => {
                        if let Some(data) = client.get_data::<StubClient>() {
                            data.release_objects(1);
                        }
                        resource.failed();
                    }
                }
            }),
            buffer_params::Request::CreateImmed {
                buffer_id,
                width,
                height,
                format,
                ..
            } => params.create(width, height).and_then(|()| {
                if !FORMATS.contains(&format) {
                    return Err(buffer_params::Error::InvalidFormat);
                }
                init.init(buffer_id, ());
                Ok(())
            }),
            _ => Ok(()),
        };
        if let Err(error) = result {
            resource.post_error(error, format!("invalid DMA-BUF params: {error:?}"));
        }
    },
    destroyed | state,
    resource,
    _data | {
        state.params.remove(&resource.id());
    },
);

ignore_requests!(feedback::ZwpLinuxDmabufFeedbackV1);
