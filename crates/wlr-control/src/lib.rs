//! Manager control protocol types, framing, socket discovery and a synchronous client.
//!
//! The protocol is specified in `docs/behavior/control.md`. This crate is shared by
//! the CLI and the wallpaper picker GUI; the manager server lives in `wlr-app` and
//! uses the same [`protocol`] types and [`framing`].
//!
//! * [`protocol`] — every frame, request, reply, event and status type with a
//!   strict serde schema (unknown fields are refused).
//! * [`framing`] — one JSON object per `\n`-terminated frame, bounded by
//!   [`framing::MAX_FRAME_BYTES`]; an incomplete frame is never decoded.
//! * [`discovery`] — locating the manager socket (`--state-dir`, then
//!   `$WLR_CONTROL_SOCKET`, then the runtime-directory link) and publishing that link.
//! * [`client`] — a synchronous client that retries only before a command is
//!   committed and sends `accept` at most once.
//! * `path_watch` — waiting for a change at a path, through links and mounts.
//! * `socket_watch` — waiting for a manager that is not running yet.
//! * `follow` — a subscription that outlives the manager and waits for it.
//!
//! # Examples
//!
//! ```no_run
//! use wlr_control::client::{Client, ClientOptions};
//! use wlr_control::protocol::{Reply, Request};
//!
//! # fn main() -> Result<(), wlr_control::client::ClientError> {
//! let client = Client::discover(None, ClientOptions::new("example/0.1"))?;
//! if let Reply::Status(status) = client.request(Request::Status {})? {
//!     for output in &status.outputs {
//!         println!("{}: {:?}", output.name, output.stage);
//!     }
//! }
//! # Ok(())
//! # }
//! ```

pub mod client;
#[cfg(unix)]
pub mod dir_watch;
pub mod discovery;
#[cfg(unix)]
pub mod follow;
pub mod fps;
pub mod framing;
#[cfg(unix)]
pub mod path_watch;
pub mod protocol;
#[cfg(unix)]
pub mod socket_watch;
#[cfg(not(unix))]
#[path = "socket_watch_unsupported.rs"]
pub mod socket_watch;
mod transport;

#[cfg(unix)]
pub use transport::{peer_pid, peer_uid};
