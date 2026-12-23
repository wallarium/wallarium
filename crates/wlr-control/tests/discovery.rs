//! Socket discovery order and runtime link publication.

mod common;

use std::{
    ffi::OsString,
    fs,
    os::unix::{fs::PermissionsExt, net::UnixListener},
};

use common::TempDir;
use wlr_control::{
    client::{Client, ClientOptions},
    discovery::{
        DiscoveryError, RUNTIME_DIR_NAME, Source, discover_from, publish_runtime_link, runtime_link,
    },
};

fn os(path: &std::path::Path) -> Option<OsString> {
    Some(path.as_os_str().to_owned())
}

#[test]
fn explicit_state_dir_wins_over_environment_and_runtime_link() {
    let state = TempDir::new();
    let runtime = TempDir::new();
    let endpoint = discover_from(
        Some(state.path()),
        Some("/elsewhere/manager.sock".into()),
        os(runtime.path()),
    )
    .unwrap();
    assert_eq!(endpoint.source(), Source::StateDir);
    assert_eq!(endpoint.path(), state.path().join("manager.sock"));
}

#[test]
fn environment_wins_over_runtime_link_and_empty_values_are_unset() {
    let runtime = TempDir::new();
    fs::create_dir(runtime.path().join(RUNTIME_DIR_NAME)).unwrap();
    fs::set_permissions(
        runtime.path().join(RUNTIME_DIR_NAME),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let endpoint =
        discover_from(None, Some("/run/x/manager.sock".into()), os(runtime.path())).unwrap();
    assert_eq!(endpoint.source(), Source::Environment);
    let endpoint = discover_from(None, Some(OsString::new()), os(runtime.path())).unwrap();
    assert_eq!(endpoint.source(), Source::RuntimeLink);
    assert_eq!(endpoint.path(), runtime_link(runtime.path()));
    assert!(matches!(
        discover_from(None, Some(OsString::new()), Some(OsString::new())),
        Err(DiscoveryError::NotConfigured)
    ));
}

#[test]
fn relative_and_non_private_locations_are_refused() {
    assert!(matches!(
        discover_from(None, Some("relative.sock".into()), None),
        Err(DiscoveryError::NotAbsolute { .. })
    ));
    assert!(matches!(
        discover_from(Some("state".as_ref()), None, None),
        Err(DiscoveryError::NotAbsolute { .. })
    ));
    let open = TempDir::new();
    fs::set_permissions(open.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        discover_from(Some(open.path()), None, None),
        Err(DiscoveryError::NotPrivate { .. })
    ));
    let runtime = TempDir::new();
    let directory = runtime.path().join(RUNTIME_DIR_NAME);
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        discover_from(None, None, os(runtime.path())),
        Err(DiscoveryError::NotPrivate { .. })
    ));
}

/// The address is known before the manager's first start and stays the same
/// after it, so a client can wait for the socket there.
#[test]
fn the_address_is_known_before_the_first_start() {
    let root = TempDir::new();
    let state = root.path().join("store");
    let before_link = discover_from(None, None, os(root.path())).unwrap();
    let before_state = discover_from(Some(&state), None, None).unwrap();
    assert_eq!(before_link.source(), Source::RuntimeLink);
    assert_eq!(before_link.path(), runtime_link(root.path()));
    assert_eq!(before_state.path(), state.join("manager.sock"));

    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let _listener = UnixListener::bind(before_state.path()).unwrap();
    publish_runtime_link(root.path(), before_state.path()).unwrap();
    assert_eq!(
        discover_from(None, None, os(root.path())).unwrap(),
        before_link
    );
    assert_eq!(
        discover_from(Some(&state), None, None).unwrap(),
        before_state
    );
    assert!(std::os::unix::net::UnixStream::connect(before_link.path()).is_ok());
}

#[test]
fn published_link_is_replaced_atomically_and_removed_only_if_ours() {
    let runtime = TempDir::new();
    let state = TempDir::new();
    let socket = state.path().join("manager.sock");
    let _listener = UnixListener::bind(&socket).unwrap();

    let first = publish_runtime_link(runtime.path(), &state.path().join("old.sock")).unwrap();
    let link = publish_runtime_link(runtime.path(), &socket).unwrap();
    assert_eq!(fs::read_link(link.path()).unwrap(), socket);
    let mode = fs::metadata(runtime.path().join(RUNTIME_DIR_NAME))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    // Only the link itself remains in the directory (no temporary names).
    assert_eq!(
        fs::read_dir(runtime.path().join(RUNTIME_DIR_NAME))
            .unwrap()
            .count(),
        1
    );

    // The link is discoverable and connectable; the client follows it.
    let endpoint = discover_from(None, None, os(runtime.path())).unwrap();
    assert_eq!(endpoint.source(), Source::RuntimeLink);
    let client = Client::new(endpoint.into_path(), ClientOptions::default());
    assert_eq!(client.socket(), link.path());

    // A stale handle whose target was replaced does not remove the new link.
    assert!(!first.remove().unwrap());
    assert!(link.path().exists());
    let path = link.path().to_owned();
    assert!(link.remove().unwrap());
    assert!(fs::symlink_metadata(path).is_err());
}

#[test]
fn publishing_refuses_a_non_private_link_directory() {
    let runtime = TempDir::new();
    let directory = runtime.path().join(RUNTIME_DIR_NAME);
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        publish_runtime_link(runtime.path(), "/tmp/x.sock".as_ref()),
        Err(DiscoveryError::NotPrivate { .. })
    ));
}
