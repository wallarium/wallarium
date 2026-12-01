use wayland_protocols::xdg::shell::server::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_server::backend::ObjectId;
use wayland_server::{DisplayHandle, Resource, WEnum};

use super::{State, next_serial};

pub(super) struct ShellSurface {
    resource: xdg_surface::XdgSurface,
    role: Option<Role>,
    configured: bool,
}

enum Role {
    Toplevel(xdg_toplevel::XdgToplevel),
    Popup(xdg_popup::XdgPopup, Rect),
}

impl Role {
    fn is_alive(&self) -> bool {
        match self {
            Self::Toplevel(toplevel) => toplevel.is_alive(),
            Self::Popup(popup, _) => popup.is_alive(),
        }
    }
}

impl ShellSurface {
    pub(super) fn configure_once(&mut self, [width, height]: [i32; 2], serial: &mut u32) {
        if self.configured {
            return;
        }
        match &self.role {
            Some(Role::Toplevel(toplevel)) if toplevel.is_alive() => {
                toplevel.configure(width, height, Vec::new());
            }
            Some(Role::Popup(popup, rect)) if popup.is_alive() => {
                popup.configure(rect.x, rect.y, rect.width, rect.height);
            }
            _ => return,
        }
        self.configured = true;
        self.resource.configure(next_serial(serial));
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Default)]
pub(super) struct Positioner {
    size: Option<(i32, i32)>,
    anchor_rect: Option<Rect>,
    anchor: Option<xdg_positioner::Anchor>,
    gravity: Option<xdg_positioner::Gravity>,
    offset: (i32, i32),
}

impl Positioner {
    fn geometry(&self) -> Option<Rect> {
        let (width, height) = self.size?;
        let anchor = self.anchor_rect?;
        use xdg_positioner::{Anchor as A, Gravity as G};
        // Express each edge as the near, middle, or far point of its axis.
        let (anchor_x, anchor_y) = match self.anchor {
            Some(A::Top) => (1, 0),
            Some(A::Bottom) => (1, 2),
            Some(A::Left) => (0, 1),
            Some(A::Right) => (2, 1),
            Some(A::TopLeft) => (0, 0),
            Some(A::BottomLeft) => (0, 2),
            Some(A::TopRight) => (2, 0),
            Some(A::BottomRight) => (2, 2),
            _ => (1, 1),
        };
        // Gravity points away from the popup edge that meets the anchor.
        let (popup_x, popup_y) = match self.gravity {
            Some(G::Top) => (1, 2),
            Some(G::Bottom) => (1, 0),
            Some(G::Left) => (2, 1),
            Some(G::Right) => (0, 1),
            Some(G::TopLeft) => (2, 2),
            Some(G::BottomLeft) => (2, 0),
            Some(G::TopRight) => (0, 2),
            Some(G::BottomRight) => (0, 0),
            _ => (1, 1),
        };
        let x =
            i64::from(anchor.x) + i64::from(self.offset.0) + i64::from(anchor.width) * anchor_x / 2
                - i64::from(width) * popup_x / 2;
        let y = i64::from(anchor.y)
            + i64::from(self.offset.1)
            + i64::from(anchor.height) * anchor_y / 2
            - i64::from(height) * popup_y / 2;
        Some(Rect {
            x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            width,
            height,
        })
    }
}

const FALLBACK_POPUP: Rect = Rect {
    x: 0,
    y: 0,
    width: 1,
    height: 1,
};

pub(super) fn register(handle: &DisplayHandle) {
    handle.create_global::<State, xdg_wm_base::XdgWmBase, _>(5, ());
}

global!(xdg_wm_base::XdgWmBase, |state, base| {
    base.ping(next_serial(&mut state.serial));
});

dispatch!(
    xdg_wm_base::XdgWmBase,
    (),
    |state, _client, base, request, _data, _handle, init| {
        match request {
            xdg_wm_base::Request::CreatePositioner { id } => {
                let positioner = init.init(id, ());
                state
                    .positioners
                    .insert(positioner.id(), Positioner::default());
            }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                let surface_id = surface.id();
                let Some(surface) = state.surfaces.get_mut(&surface_id) else {
                    base.post_error(
                        xdg_wm_base::Error::InvalidSurfaceState,
                        "missing stub surface state",
                    );
                    return;
                };
                if surface.shell.is_some() {
                    base.post_error(
                        xdg_wm_base::Error::Role,
                        "surface already has an xdg_surface",
                    );
                    return;
                }
                surface.shell = Some(ShellSurface {
                    resource: init.init(id, surface_id),
                    role: None,
                    configured: false,
                });
            }
            _ => {}
        }
    },
);

dispatch!(
    xdg_positioner::XdgPositioner,
    (),
    |state, _client, resource, request, _data, _handle, _init| {
        let Some(positioner) = state.positioners.get_mut(&resource.id()) else {
            resource.post_error(
                xdg_positioner::Error::InvalidInput,
                "missing stub positioner state",
            );
            return;
        };
        match request {
            xdg_positioner::Request::SetSize { width, height } if width > 0 && height > 0 => {
                positioner.size = Some((width, height));
            }
            xdg_positioner::Request::SetAnchorRect {
                x,
                y,
                width,
                height,
            } if width >= 0 && height >= 0 => {
                positioner.anchor_rect = Some(Rect {
                    x,
                    y,
                    width,
                    height,
                });
            }
            xdg_positioner::Request::SetAnchor {
                anchor: WEnum::Value(anchor),
            } => {
                positioner.anchor = Some(anchor);
            }
            xdg_positioner::Request::SetGravity {
                gravity: WEnum::Value(gravity),
            } => {
                positioner.gravity = Some(gravity);
            }
            xdg_positioner::Request::SetOffset { x, y } => {
                positioner.offset = (x, y);
            }
            _ => {}
        }
    },
    destroyed | state,
    resource,
    _data | {
        state.positioners.remove(&resource.id());
    },
);

dispatch!(
    xdg_surface::XdgSurface,
    ObjectId,
    |state, _client, resource, request, surface_id, _handle, init| {
        if !matches!(
            request,
            xdg_surface::Request::GetToplevel { .. } | xdg_surface::Request::GetPopup { .. }
        ) {
            return;
        }
        let Some(shell) = state
            .surfaces
            .get_mut(surface_id)
            .and_then(|surface| surface.shell.as_mut())
        else {
            resource.post_error(
                xdg_surface::Error::NotConstructed,
                "missing stub xdg_surface state",
            );
            return;
        };
        if shell.role.as_ref().is_some_and(Role::is_alive) {
            resource.post_error(
                xdg_surface::Error::AlreadyConstructed,
                "xdg_surface already has a role object",
            );
            return;
        }
        let role = match request {
            xdg_surface::Request::GetToplevel { id } => {
                let toplevel = init.init(id, ());
                if toplevel.version() >= 5 {
                    toplevel.wm_capabilities(Vec::new());
                }
                Role::Toplevel(toplevel)
            }
            xdg_surface::Request::GetPopup { id, positioner, .. } => {
                let rect = state
                    .positioners
                    .get(&positioner.id())
                    .and_then(Positioner::geometry)
                    .unwrap_or(FALLBACK_POPUP);
                Role::Popup(init.init(id, ()), rect)
            }
            _ => return,
        };
        shell.role = Some(role);
        shell.configured = false;
    },
    destroyed | state,
    resource,
    surface_id | {
        if let Some(surface) = state.surfaces.get_mut(surface_id)
            && surface
                .shell
                .as_ref()
                .is_some_and(|shell| shell.resource.id() == resource.id())
        {
            surface.shell = None;
        }
    },
);

ignore_requests!(xdg_popup::XdgPopup, xdg_toplevel::XdgToplevel);
