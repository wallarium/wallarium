//! Bounded native presentation (Wayland or X11 on Linux, chosen at run time;
//! AppKit on macOS) with explicitly selected surface-local pointer input.

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod appkit;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod appkit_output_watch;
// Pure rules of the AppKit backend, compiled and tested on every OS. The
// AppKit loop drives only part of the machinery below (no seats, no
// withdrawal receipts), so its dead-code allowance stays on macOS too.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod appkit_screen;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod attempt_work;
#[cfg(target_os = "linux")]
mod backend;
pub mod bench;
// Live cadence log of the Wayland loop; empty without the `sim` feature.
#[cfg(target_os = "linux")]
mod cadence_probe;
mod compositor;
#[cfg(unix)]
pub mod dbus;
pub mod desktop;
#[cfg(target_os = "linux")]
mod desktop_end;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod desktop_stacking;
mod display_hold;
#[cfg(target_os = "linux")]
mod display_session;
#[cfg(all(test, target_os = "linux"))]
#[path = "fake_compositor_tests.rs"]
mod fake_compositor;
#[cfg(all(test, target_os = "linux"))]
#[path = "fake_x_server_tests.rs"]
mod fake_x_server;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod frame_requests;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod frame_stats;
#[cfg(target_os = "linux")]
mod gnome;
mod idle;
#[cfg(target_os = "linux")]
mod layer_order;
// Main-thread release of the AppKit window, portable so it is tested on
// every OS (decision `platform/macos-target-release-never-waits`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod main_release;
pub mod measurement;
#[allow(unsafe_code)]
mod native;
mod output_watch;
// macOS output watch rules, portable so they are tested on every OS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod output_watch_rules;
mod outputs;
// The loop machinery below (schedule, surface input, visual withdrawal, attempt
// helpers) is backend-neutral but only the Wayland backend drives it; off Linux
// it is type-checked by the portability gate and otherwise unused (decision `platform/cfg-module-boundary`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod platform;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod schedule;
#[cfg(unix)]
mod session_lock;
#[cfg(feature = "sim")]
pub mod sim;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod surface_input;
mod toplevels;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod vblank;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod visual;
mod wake;
#[cfg(target_os = "linux")]
mod wayland_watch;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
mod x11_desktop;

pub use compositor::{
    CompositorDetection, CompositorProfile, ProbeError, ProfileSource, check_background,
    detect_compositor, probe_compositor,
};
#[cfg(target_os = "linux")]
pub use desktop_end::DesktopEnd;
pub use desktop_stacking::{DesktopManager, DesktopStacking, StackingRule, StackingWarning};
pub use display_hold::{DisplayHoldError, hold_display};
#[cfg(target_os = "linux")]
pub use display_session::{DisplayQuestion, DisplayWitness, display_server};
pub use frame_stats::{FrameSource, FrameStats};
#[cfg(target_os = "linux")]
pub use gnome::GnomeRefusal;
pub use idle::{IdleMonitor, IdleSnapshot};
pub use native::NativeTarget;
pub use output_watch::{OutputWatch, OutputsSnapshot, WatchedOutputs};
pub use outputs::{
    LogicalGeometry, OutputDescription, OutputTransform, OutputsError, ScaleSource,
    enumerate_outputs,
};
pub use platform::{
    FactoryError, FpsMode, HoldReceipt, MeasurementSubmission, OutputMode, PhysicalSize,
    PlatformError, PresentOutcome, Presenter, RefreshDivisor, RunOptions, RunReport, StopReason,
    StopToken, StopWakeRegistration, SurfaceHold, SurfaceSize, retire_presenter, run,
};
/// Measured runs exist only with the Wayland backend (decision `platform/cfg-module-boundary`).
#[cfg(target_os = "linux")]
pub use platform::{MeasurementSession, run_with_measurement};
#[cfg(unix)]
pub use toplevels::watch_toplevels;
pub use toplevels::{MAX_TOPLEVELS, Toplevel, ToplevelError, ToplevelLayout};

#[cfg(unix)]
pub use session_lock::{SessionLockError, watch_session_lock};
pub use surface_input::{
    PointerCancelReason, PointerPolicy, SurfaceInputEvent, SurfaceInputGeometry,
    SurfaceInputIdentity, SurfacePointerEvent, SurfacePointerKind,
};
pub use visual::{VisualBinding, VisualFence, VisualWithdrawalReceipt, VisualWithdrawalRequest};
pub use wake::{PresentationWakeSource, presentation_wake};
