use wayland_server::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_server::{Client, DataInit, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak};

use super::shell::ShellSurface;
use super::{State, StubClient, disconnect_for_object_limit};

#[derive(Default)]
pub(super) struct Surface {
    pending_buffer: Option<Weak<wl_buffer::WlBuffer>>,
    frame_callbacks: Vec<wl_callback::WlCallback>,
    pub(super) shell: Option<ShellSurface>,
}

pub(super) fn register(handle: &DisplayHandle) {
    handle.create_global::<State, wl_compositor::WlCompositor, _>(4, ());
    handle.create_global::<State, wl_shm::WlShm, _>(1, ());
    handle.create_global::<State, wl_output::WlOutput, _>(4, ());
}

impl GlobalDispatch<wl_compositor::WlCompositor, ()> for State {
    fn can_view(client: Client, _: &()) -> bool {
        let Some(client) = client.get_data::<StubClient>() else {
            return false;
        };
        // The Rust backend handles get_registry internally and calls can_view once
        // per global to advertise it on the new registry. Charge that registry on
        // the compositor check only. check_bind also calls us once, so that call
        // pays for the compositor binding instead.
        if client.reserve_object() {
            return true;
        }
        // can_view runs with the backend lock held. Shut down the transport
        // directly here so registry-only clients are also disconnected.
        client.shutdown();
        false
    }

    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_compositor::WlCompositor>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

dispatch!(
    wl_compositor::WlCompositor,
    (),
    |state, _client, _compositor, request, _data, _handle, init| {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let surface = init.init(id, ());
                state.surfaces.insert(surface.id(), Surface::default());
            }
            wl_compositor::Request::CreateRegion { id } => {
                init.init(id, ());
            }
            _ => {}
        }
    },
);

dispatch!(
    wl_surface::WlSurface,
    (),
    |state, client, resource, request, _data, handle, init| {
        let Some(surface) = state.surfaces.get_mut(&resource.id()) else {
            resource.post_error(
                wl_surface::Error::InvalidSize,
                "missing Wayland surface state",
            );
            return;
        };
        let Some(client_data) = client.get_data::<StubClient>() else {
            disconnect_for_object_limit(client, handle);
            return;
        };
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                surface.pending_buffer = buffer.as_ref().map(Resource::downgrade);
            }
            wl_surface::Request::Frame { callback } => {
                surface.frame_callbacks.push(init.init(callback, ()));
            }
            wl_surface::Request::Commit => {
                // Wayland frame timestamps are milliseconds modulo 2^32.
                let time_ms = state.started.elapsed().as_millis() as u32;
                if let Some(shell) = &mut surface.shell {
                    shell.configure_once(state.output, &mut state.serial);
                }
                client_data.release_objects(surface.frame_callbacks.len());
                for callback in surface.frame_callbacks.drain(..) {
                    callback.done(time_ms);
                }
                if let Some(buffer) = surface.pending_buffer.take()
                    && let Ok(buffer) = buffer.upgrade()
                {
                    buffer.release();
                }
            }
            wl_surface::Request::Destroy => {
                let backend = handle.backend_handle();
                for callback in surface.frame_callbacks.drain(..) {
                    if backend.destroy_object::<State>(&callback.id()).is_ok() {
                        client_data.release_objects(1);
                    }
                }
            }
            wl_surface::Request::SetBufferScale { scale } if scale <= 0 => {
                resource.post_error(wl_surface::Error::InvalidScale, "nonpositive buffer scale");
            }
            wl_surface::Request::SetBufferTransform {
                transform: WEnum::Unknown(_),
            } => {
                resource.post_error(
                    wl_surface::Error::InvalidTransform,
                    "unknown buffer transform",
                );
            }
            _ => {}
        }
    },
    destroyed | state,
    surface,
    _data | {
        state.surfaces.remove(&surface.id());
    },
);

global!(wl_shm::WlShm, |_state, shm| {
    shm.format(wl_shm::Format::Argb8888);
    shm.format(wl_shm::Format::Xrgb8888);
});

dispatch!(wl_shm::WlShm, (), |_state,
                              _client,
                              shm,
                              request,
                              _data,
                              _handle,
                              init| {
    if let wl_shm::Request::CreatePool { id, size, .. } = request {
        if size <= 0 {
            shm.post_error(wl_shm::Error::InvalidStride, "nonpositive shm pool size");
            return;
        }
        // The stub never reads the pool. Dropping its fd is enough.
        init.init(id, ());
    }
},);

dispatch!(
    wl_shm_pool::WlShmPool,
    (),
    |_state, _client, pool, request, _data, _handle, init| {
        if let wl_shm_pool::Request::CreateBuffer {
            id,
            offset,
            width,
            height,
            stride,
            format,
        } = request
        {
            if !matches!(
                format,
                WEnum::Value(wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888)
            ) {
                pool.post_error(
                    // The stub binds wl_shm v1. Its errors apply to the pool
                    // request as well, on the object that received it.
                    wl_shm::Error::InvalidFormat,
                    "unadvertised shm buffer format",
                );
                return;
            }
            if offset < 0 || width <= 0 || height <= 0 || i64::from(stride) < i64::from(width) * 4 {
                pool.post_error(
                    wl_shm_pool::Error::InvalidStride,
                    "invalid shm buffer offset, size, or stride",
                );
                return;
            }
            init.init(id, ());
        }
    },
);

global!(wl_output::WlOutput, |state, output| {
    // A bind may be dispatched while a resize wake is still pending.
    update_output(state);
    let [width, height] = state.output;
    output.geometry(
        0,
        0,
        (width / 4).max(1),
        (height / 4).max(1),
        wl_output::Subpixel::Unknown,
        "Wallarium".into(),
        "stub".into(),
        wl_output::Transform::Normal,
    );
    send_mode(&output, state.output);
    if output.version() >= 2 {
        output.scale(1);
    }
    if output.version() >= 4 {
        output.name("WLR-STUB-1".into());
        output.description("Wayland stub output".into());
    }
    if output.version() >= 2 {
        output.done();
    }
    state.outputs.insert(output.id(), output);
});

pub(super) fn update_output(state: &mut State) {
    let output = state
        .requested_output
        .lock()
        .expect("Wayland requested_output mutex poisoned")
        .output;
    if state.output == output {
        return;
    }
    state.output = output;
    for resource in state.outputs.values() {
        send_mode(resource, output);
        if resource.version() >= 2 {
            resource.done();
        }
    }
}

fn send_mode(output: &wl_output::WlOutput, [width, height]: [i32; 2]) {
    output.mode(
        wl_output::Mode::Current | wl_output::Mode::Preferred,
        width,
        height,
        60_000,
    );
}

dispatch!(
    wl_output::WlOutput,
    (),
    |_state, _client, _resource, _request, _data, _handle, _init| {},
    destroyed | state,
    output,
    _data | {
        state.outputs.remove(&output.id());
    },
);

ignore_requests!(
    wl_buffer::WlBuffer,
    wl_callback::WlCallback,
    wl_region::WlRegion,
);
