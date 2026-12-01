//! Requests focus using the native window behind the Slint picker.

use slint::winit_030::{
    WinitWindowAccessor,
    winit::{
        raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
        window::UserAttentionType,
    },
};
use wlr_gui::activation::Raise;

/// Focus adapter for the picker on the UI thread.
pub struct WinitRaise<'a>(pub &'a slint::Window);

impl Raise for WinitRaise<'_> {
    fn focus(&self) {
        let _ = self.0.with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
        });
    }

    fn is_wayland(&self) -> bool {
        self.0
            .with_winit_window(|window| {
                matches!(
                    window.display_handle().map(|handle| handle.as_raw()),
                    Ok(RawDisplayHandle::Wayland(_))
                )
            })
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn activate(&self, token: &str) -> Result<(), String> {
        self.0
            .with_winit_window(|window| wayland::activate(window, token))
            .ok_or_else(|| "winit window is unavailable".to_owned())?
    }

    #[cfg(not(target_os = "linux"))]
    fn activate(&self, _token: &str) -> Result<(), String> {
        Err("xdg-activation is Linux-only".into())
    }

    #[cfg(target_os = "linux")]
    fn focus_by_compositor(&self) -> Option<Result<u64, String>> {
        use std::{env, path::Path, process};
        use wlr_gui::{APP_ID, niri};

        let socket = env::var_os(niri::SOCKET_ENV).filter(|value| !value.is_empty())?;
        Some(
            niri::focus_own_window(Path::new(&socket), process::id(), APP_ID)
                .map_err(|error| error.to_string()),
        )
    }

    #[cfg(not(target_os = "linux"))]
    fn focus_by_compositor(&self) -> Option<Result<u64, String>> {
        None
    }

    fn activate_with_own_token(&self) {
        let _ = self.0.with_winit_window(|window| {
            window.request_user_attention(Some(UserAttentionType::Informational));
        });
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::{cell::RefCell, ffi::c_void, mem::ManuallyDrop, ptr::NonNull};

    use slint::winit_030::winit::{
        raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
        window::Window,
    };
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_surface::WlSurface},
    };
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{
        Request, XdgActivationV1,
    };

    struct ActivationCache<K, V> {
        // Winit may have disconnected by the time an entry is replaced or
        // this thread-local cache is dropped. Guest destructors touch the
        // display's proxies and queue, so keep the values in ManuallyDrop.
        entry: Option<(K, ManuallyDrop<V>)>,
    }

    impl<K: Eq, V> ActivationCache<K, V> {
        const fn new() -> Self {
            Self { entry: None }
        }

        fn with<R, E>(
            &mut self,
            key: K,
            bind: impl FnOnce() -> Result<V, E>,
            use_value: impl FnOnce(&mut V) -> Result<R, E>,
        ) -> Result<R, E> {
            let value = match &mut self.entry {
                Some((cached_key, value)) if *cached_key == key => value,
                entry => {
                    *entry = None;
                    &mut entry.insert((key, ManuallyDrop::new(bind()?))).1
                }
            };
            // Keep the guest on use errors. Rebinding would use the same
            // display and leave this guest's queue and proxies behind.
            use_value(value)
        }
    }

    // The picker uses one winit display for its event loop's entire run.
    thread_local! {
        static ACTIVATION: RefCell<ActivationCache<NonNull<c_void>, BoundActivation>> =
            const { RefCell::new(ActivationCache::new()) };
    }

    struct BoundActivation {
        connection: Connection,
        queue: EventQueue<ActivationQueue>,
        activation: XdgActivationV1,
    }

    impl BoundActivation {
        fn bind(connection: Connection) -> Result<Self, String> {
            let (globals, queue) = registry_queue_init::<ActivationQueue>(&connection)
                .map_err(|error| format!("reading Wayland globals: {error}"))?;
            let activation = globals.bind::<XdgActivationV1, _, _>(&queue.handle(), 1..=1, ());
            // The registry stays on the guest queue when wl_fixes is unavailable.
            globals.destroy();
            let activation =
                activation.map_err(|error| format!("binding xdg_activation_v1: {error}"))?;
            Ok(Self {
                connection,
                queue,
                activation,
            })
        }

        fn activate(&mut self, surface_id: ObjectId, token: &str) -> Result<(), String> {
            self.queue
                .dispatch_pending(&mut ActivationQueue)
                .map_err(|error| format!("dispatching Wayland activation events: {error}"))?;
            let surface = WlSurface::from_id(&self.connection, surface_id)
                .map_err(|error| format!("borrowing wl_surface: {error}"))?;

            // The generated convenience method discards send errors.
            self.activation
                .send_request(Request::Activate {
                    token: token.into(),
                    surface,
                })
                .map_err(|error| format!("sending xdg_activation_v1.activate: {error}"))?;
            self.connection
                .flush()
                .map_err(|error| format!("flushing Wayland connection: {error}"))
        }
    }

    struct ActivationQueue;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ActivationQueue {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    delegate_noop!(ActivationQueue: ignore XdgActivationV1);

    pub(super) fn activate(window: &Window, token: &str) -> Result<(), String> {
        // The Wayland bindings convert strings to C strings when encoding requests.
        if token.is_empty() || token.as_bytes().contains(&0) {
            return Err("invalid activation token".into());
        }
        let display = window
            .display_handle()
            .map_err(|error| format!("getting display handle: {error}"))?;
        let surface = window
            .window_handle()
            .map_err(|error| format!("getting window handle: {error}"))?;
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
            (display.as_raw(), surface.as_raw())
        else {
            return Err("window and display handles must both be Wayland".into());
        };

        #[allow(unsafe_code)]
        // SAFETY: the raw window handle points to the borrowed winit window's
        // live wl_surface on the same display. The ID and proxy stay within the
        // event-loop callback and the surface remains owned by winit.
        let surface_id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }
                .map_err(|error| format!("getting wl_surface ID: {error}"))?;

        let key = display.display;
        ACTIVATION.with_borrow_mut(|cache| {
            cache.with(
                key,
                || {
                    #[allow(unsafe_code)]
                    // SAFETY: winit owns the live display for this window. Guest
                    // access is confined to with_winit_window on the UI thread
                    // for the matching display. Failed binds drop the guest
                    // while the display is live. Successful binds stay cached
                    // even on use errors, and ManuallyDrop skips guest cleanup
                    // on replacement or thread exit, when winit may have disconnected.
                    let backend = unsafe { Backend::from_foreign_display(key.as_ptr().cast()) };
                    BoundActivation::bind(Connection::from_backend(backend))
                },
                |activation| activation.activate(surface_id, token),
            )
        })
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;

        use super::ActivationCache;

        #[test]
        fn reuses_the_binding_until_the_key_changes() {
            let mut cache = ActivationCache::new();
            let calls = Cell::new(0);
            let bind = || {
                calls.set(calls.get() + 1);
                Ok::<_, ()>(calls.get())
            };

            assert_eq!(cache.with(1, bind, |value| Ok(*value)), Ok(1));
            assert_eq!(cache.with(1, bind, |value| Ok(*value)), Ok(1));
            assert_eq!(calls.get(), 1);
            assert_eq!(cache.with(2, bind, |value| Ok(*value)), Ok(2));
            assert_eq!(calls.get(), 2);
        }

        #[test]
        fn retries_a_failed_bind() {
            let mut cache = ActivationCache::new();
            let mut calls = 0;
            let mut bind = || {
                calls += 1;
                if calls == 1 {
                    Err("bind failed")
                } else {
                    Ok(())
                }
            };

            assert_eq!(cache.with(1, &mut bind, |_| Ok(())), Err("bind failed"));
            assert_eq!(cache.with(1, &mut bind, |_| Ok(())), Ok(()));
            assert_eq!(calls, 2);
        }

        #[test]
        fn reuses_the_binding_after_failed_sends() {
            const FAILED_SENDS: usize = 8;

            let mut cache = ActivationCache::new();
            let mut calls = 0;
            let mut bind = || {
                calls += 1;
                Ok(calls)
            };

            for attempt in 1..=FAILED_SENDS {
                assert_eq!(
                    cache.with(1, &mut bind, |value| {
                        assert_eq!(*value, 1, "binding on send attempt {attempt}");
                        Err::<(), _>("send failed")
                    }),
                    Err("send failed")
                );
            }
            assert_eq!(cache.with(1, &mut bind, |value| Ok(*value)), Ok(1));
            assert_eq!(calls, 1);
        }

        #[test]
        fn never_drops_cached_values() {
            struct CountDrop<'a>(&'a Cell<usize>);

            impl Drop for CountDrop<'_> {
                fn drop(&mut self) {
                    self.0.set(self.0.get() + 1);
                }
            }

            let drops = Cell::new(0);
            let bind = || Ok(CountDrop(&drops));
            {
                let mut cache = ActivationCache::new();
                assert_eq!(cache.with(1, bind, |_| Ok(())), Ok(()));
                assert_eq!(cache.with(2, bind, |_| Ok(())), Ok(()));
                assert_eq!(
                    cache.with(2, bind, |_| Err::<(), _>("send failed")),
                    Err("send failed")
                );
                assert_eq!(cache.with(2, bind, |_| Ok(())), Ok(()));
            }
            assert_eq!(drops.get(), 0);
        }
    }
}
