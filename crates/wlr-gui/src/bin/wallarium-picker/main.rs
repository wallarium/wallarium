//! `wallarium-picker`: the wallpaper picker window.
//!
//! Started on demand (launcher, tray, key binding) and exits when the window
//! closes. A second launch shows the running window instead of opening another.
//! It is a client of the manager control protocol 3 and has no other access
//! to the engine.

mod app;
mod frame_stats;
#[cfg(all(test, target_os = "linux"))]
mod keyboard_tests;
mod media;
mod opening_size;
#[cfg(target_os = "linux")]
mod plasma_ui;
mod raise;
mod service_ui;
mod view;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, bail};
use slint::ComponentHandle;
use wlr_gui::{
    activation,
    instance::{self, AcquireError, Instance, Launch},
};

slint::include_modules!();

const USAGE: &str = "\
usage: wallarium-picker [--page catalog|monitors|settings] [--socket PATH]

Opens the wallpaper picker, or shows the running one.

  --page PAGE     page to show (catalog, monitors, settings)
  --socket PATH   manager control socket (default: $WLR_CONTROL_SOCKET, then
                  $XDG_RUNTIME_DIR/wallarium/manager.sock)
  --select TEXT   select the first wallpaper whose title contains TEXT
  --all-monitors  target every connected monitor when applying
  --apply         apply the selected wallpaper once the engine has checked it
  --version       print the version
";

fn main() -> anyhow::Result<()> {
    let mut launch = Launch::default();
    let mut socket: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--page" => {
                let value = args.next().context("--page needs a value")?;
                launch.page = value.parse().map_err(anyhow::Error::msg)?;
            }
            "--socket" => socket = Some(args.next().context("--socket needs a path")?.into()),
            "--select" => launch.select = Some(args.next().context("--select needs a text")?),
            "--all-monitors" => launch.all_monitors = true,
            "--apply" => launch.apply = true,
            "--version" => {
                println!("wallarium-picker {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            // Positional page, as the tray passes it.
            other if !other.starts_with('-') => {
                launch.page = other.parse().map_err(anyhow::Error::msg)?;
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }

    // Only a forwarded launch uses this field. The first instance leaves the
    // token in the environment for Slint to read when creating its window.
    launch.activation_token =
        match activation::token_from_env(std::env::var_os(activation::TOKEN_ENV)) {
            Ok(token) => token,
            Err(length) => {
                eprintln!(
                    "wallarium-picker: dropped activation token of {length} bytes (limit {} bytes)",
                    activation::MAX_ACTIVATION_TOKEN_BYTES
                );
                None
            }
        };

    let instance_dir = std::env::var_os("WLR_GUI_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(instance::runtime_dir);
    let primary = match instance_dir {
        Some(dir) => match instance::acquire(&dir, &launch) {
            Ok(Instance::Forwarded) => return Ok(()),
            Ok(Instance::Primary(primary)) => Some(primary),
            Err(AcquireError::Unavailable(error)) => {
                eprintln!("wallarium-picker: single-instance check skipped: {error}");
                None
            }
            Err(error @ AcquireError::ForwardFailed(_)) => return Err(error.into()),
        },
        None => {
            eprintln!(
                "wallarium-picker: single-instance check skipped: ${} is not set",
                wlr_control::discovery::RUNTIME_DIR_ENV
            );
            None
        }
    };

    let opening_size = opening_size::OpeningSize::default();
    slint::BackendSelector::new()
        .with_winit_custom_application_handler(opening_size.clone())
        .select()
        .context("starting the window system")?;
    let window = AppWindow::new().context("creating the window")?;
    opening_size.watch(&window);
    // Wayland app_id / X11 class: what compositor rules (niri `match app-id`)
    // and the launcher (`StartupWMClass` of the .desktop file) match on.
    slint::set_xdg_app_id(wlr_gui::APP_ID).context("setting the window app_id")?;
    let focus_search = launch.page == instance::Page::Catalog;
    // Screenshot scripts only (artifacts/gui-shots): open a state that needs a
    // click, e.g. `check=DP-1,DP-2`.
    let demo = std::env::var("WLR_GUI_DEMO").ok();
    app::App::install(
        &window,
        app::Options {
            socket,
            launch,
            demo,
        },
    )?;
    service_ui::install(&window);
    #[cfg(target_os = "linux")]
    plasma_ui::install(&window);
    if let Some(primary) = primary {
        primary.serve(|launch| app::post(move |app| app.launch(launch)))?;
    }
    if focus_search {
        window.invoke_focus_search();
    }
    // The process ends with its window. Closing saves what matters at once and
    // arms a deadline: a live check saw a picker started from the tray outlive
    // its closed window until SIGTERM, and nothing left may keep it running.
    window.window().on_close_requested(|| {
        app::with_app(app::App::shutdown);
        end_after(EXIT_DEADLINE);
        slint::CloseRequestResponse::HideWindow
    });
    window.run().context("running the window")?;
    app::with_app(app::App::shutdown);
    Ok(())
}

/// Longest time the process may live on after its window closed.
const EXIT_DEADLINE: Duration = Duration::from_secs(1);

/// Ends the process after `deadline` unless it has exited by then. The normal
/// exit takes a fraction of that; this only stops a process that something
/// (a thread, a destructor, a blocked write) would keep alive without a window.
fn end_after(deadline: Duration) {
    let spawned = std::thread::Builder::new()
        .name("wlr-gui-exit".into())
        .spawn(move || {
            std::thread::sleep(deadline);
            eprintln!(
                "wallarium-picker: still running {} ms after the window closed; ending",
                deadline.as_millis()
            );
            // The default action of SIGTERM ends the process without running
            // user-space cleanup that may be what holds it.
            #[cfg(unix)]
            let _ = rustix::process::kill_process(
                rustix::process::getpid(),
                rustix::process::Signal::TERM,
            );
            #[cfg(not(unix))]
            std::process::exit(0);
        });
    if let Err(error) = spawned {
        eprintln!("wallarium-picker: exit deadline not armed: {error}");
    }
}

/// Opens `dir` in the platform file manager.
pub fn open_in_file_manager(dir: &Path) {
    #[cfg(target_os = "linux")]
    let program = "xdg-open";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if let Ok(mut child) = std::process::Command::new(program).arg(dir).spawn() {
        // Reap the helper so it does not linger as a zombie.
        std::thread::spawn(move || child.wait());
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = dir;
}
