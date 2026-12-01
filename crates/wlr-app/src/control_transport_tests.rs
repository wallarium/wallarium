//! The peer check's contract: a connected local socket names the process and
//! user on its other end, or the OS has no answer (`ENOTSUP`) — never a
//! weaker or foreign identity. Linux must answer; what other systems answer
//! belongs to their port (backlog p2 of the main-2026-11-23 review).
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

use super::peer_credentials;

#[test]
fn peer_credentials_of_a_socket_pair_name_this_process_or_are_refused() {
    let (near, far) = socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .expect("socket pair");
    for end in [&near, &far] {
        match peer_credentials(end) {
            Ok(peer) => {
                assert_eq!(peer.uid, rustix::process::getuid(), "peer user");
                assert_eq!(peer.pid, rustix::process::getpid(), "peer process");
            }
            Err(error) => {
                assert_eq!(error, rustix::io::Errno::NOTSUP, "only a refusal");
                #[cfg(target_os = "linux")]
                panic!("Linux answers with SO_PEERCRED");
            }
        }
    }
}
