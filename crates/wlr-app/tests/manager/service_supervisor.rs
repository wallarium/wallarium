//! The Linux service supervisor adapter: `systemctl show` parsing and the
//! user-systemd parent checks, over fixtures and this test process.
use super::*;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
/// A private temporary directory, removed on drop.
struct Fixture {
    directory: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "wlr-service-supervisor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        Self { directory }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

// Regression for the 2026-11-25 12:57 incident where Shared quiesce missed certification by the 25 s deadline.
#[cfg(target_os = "linux")]
#[test]
fn one_attestation_window_bounds_both_unit_queries() {
    let query = || {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'Id=x.service\\n' && exec /bin/sleep 2"]);
        command
    };

    let start = Instant::now();
    let deadline = start + UNIT_QUERY_WAIT;
    let first = read_unit_query_output(query(), deadline);
    let second = read_unit_query_output(query(), deadline);
    let elapsed = start.elapsed();

    assert_eq!(
        first.expect("the first query should finish within the attestation window"),
        b"Id=x.service\n"
    );
    let error = second.expect_err("the second query should exhaust the shared deadline");
    assert_eq!(error.to_string(), "service property query timed out");
    assert!(
        elapsed < UNIT_QUERY_WAIT + Duration::from_secs(1),
        "both queries took {elapsed:?}"
    );
}

#[test]
fn systemctl_show_output_parses_verbatim_values_and_refuses_ambiguity() {
    let parsed = parse_properties(
        b"Id=wallarium.service\nMainPID=4242\nDelegateSubgroup=\nExecStop={ path=/opt/wallarium/wallarium-session ; argv[]=/opt/wallarium/wallarium-session stop ; ignore_errors=no ; start_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n",
    )
    .unwrap();
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed["Id"], "wallarium.service");
    assert_eq!(parsed["MainPID"], "4242");
    assert_eq!(
        parsed["DelegateSubgroup"], "",
        "an empty value stays present"
    );
    assert_eq!(
        parsed["ExecStop"],
        "{ path=/opt/wallarium/wallarium-session ; argv[]=/opt/wallarium/wallarium-session stop ; ignore_errors=no ; start_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }",
        "the value is everything after the first '='"
    );
    assert!(parse_properties(b"").unwrap().is_empty());
    for (case, bytes) in [
        ("line without '='", b"Id=a.service\nMainPID\n".as_slice()),
        ("repeated key", b"MainPID=1\nMainPID=2\n".as_slice()),
        ("not UTF-8", b"Id=\xff\n".as_slice()),
    ] {
        assert!(parse_properties(bytes).is_err(), "{case}");
    }
}

#[test]
fn service_epoch_parent_peer_requires_exact_kernel_parent_uid_and_stable_lifetimes() {
    let host = Lifetime {
        pid: 50,
        starttime: 70,
    };
    let manager = Lifetime {
        pid: 100,
        starttime: 200,
    };
    validate_parent_peer(&host, &manager, 1000, (50, 1000), Some(70), Some((50, 200))).unwrap();
    for (case, peer, host_start, own) in [
        ("wrong-peer-pid", (51, 1000), Some(70), Some((50, 200))),
        ("wrong-peer-uid", (50, 1001), Some(70), Some((50, 200))),
        ("host-reused", (50, 1000), Some(71), Some((50, 200))),
        ("host-absent", (50, 1000), None, Some((50, 200))),
        ("manager-reparented", (50, 1000), Some(70), Some((51, 200))),
        ("manager-reused", (50, 1000), Some(70), Some((50, 201))),
        ("manager-absent", (50, 1000), Some(70), None),
    ] {
        assert!(
            validate_parent_peer(&host, &manager, 1000, peer, host_start, own).is_err(),
            "{case}"
        );
    }
}

/// Stand-in for the root-controlled file check (decision `platform/trusted-external-tool`): the binaries a
/// trusted file system holds, including a lib64 distribution layout.
fn trusted_fixture(path: &[u8]) -> bool {
    matches!(
        path,
        b"/usr/lib/systemd/systemd"
            | b"/lib/systemd/systemd"
            | b"/usr/lib64/systemd/systemd"
            | b"/opt/writable/bin/bash"
    )
}

/// Backlog 1/27: after `daemon-reexec` the same user manager runs as
/// `systemd --user --deserialize=N`; refusing it made every Shared ExecStop
/// fail with "service attestation unavailable".
#[test]
fn service_epoch_user_systemd_argv_accepts_reexecuted_manager_only() {
    let accept: [&[&[u8]]; 6] = [
        &[b"/usr/lib/systemd/systemd", b"--user"],
        &[b"/lib/systemd/systemd", b"--user"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize=8"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize=0"],
        &[
            b"/usr/lib/systemd/systemd",
            b"--user",
            b"--deserialize",
            b"31",
        ],
        &[
            b"/lib/systemd/systemd",
            b"--user",
            b"--deserialize=4294967295",
        ],
    ];
    for argv in accept {
        assert!(user_systemd_argv(argv, trusted_fixture), "{argv:?}");
    }
    let refuse: [&[&[u8]]; 16] = [
        &[],
        &[b"/usr/lib/systemd/systemd"],
        &[b"/usr/lib/systemd/systemd", b"--system"],
        &[b"/usr/lib/systemd/systemd", b"--system", b"--deserialize=8"],
        &[b"/tmp/systemd", b"--user"],
        &[b"systemd", b"--user"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize="],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize=-1"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize=08"],
        &[
            b"/usr/lib/systemd/systemd",
            b"--user",
            b"--deserialize=12345678901",
        ],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize=8x"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--deserialize"],
        &[b"/usr/lib/systemd/systemd", b"--user", b"--switched-root"],
        &[
            b"/usr/lib/systemd/systemd",
            b"--user",
            b"--deserialize=8",
            b"--unit=x",
        ],
        &[b"/usr/lib/systemd/systemd", b"--deserialize=8", b"--user"],
        &[
            b"/usr/lib/systemd/systemd",
            b"--user",
            b"--deserialize",
            b"8",
            b"9",
        ],
    ];
    for argv in refuse {
        assert!(!user_systemd_argv(argv, trusted_fixture), "{argv:?}");
    }
}

#[test]
fn split_command_line_preserves_empty_arguments() {
    let cases: [(&[u8], &[&[u8]]); 5] = [
        (b"a\0\0b\0", &[b"a", b"", b"b"]),
        (b"a\0b\0\0", &[b"a", b"b", b""]),
        (b"a\0b", &[b"a", b"b"]),
        (b"\0", &[b""]),
        (b"", &[]),
    ];
    for (raw, expected) in cases {
        assert_eq!(split_command_line(raw).as_slice(), expected, "{raw:?}");
    }
}

#[test]
fn service_epoch_user_systemd_argv_rejects_extra_empty_argument() {
    let argv = split_command_line(b"/usr/lib/systemd/systemd\0--user\0");
    assert!(user_systemd_argv(&argv, trusted_fixture), "{argv:?}");

    let argv = split_command_line(b"/usr/lib/systemd/systemd\0--user\0\0");
    assert!(!user_systemd_argv(&argv, trusted_fixture), "{argv:?}");
}

/// Decision `groups/service-attestation-by-contract`: argv[0] is any trusted file named `systemd`, not one
/// distribution's path; an untrusted or differently named binary is refused.
#[test]
fn service_epoch_user_systemd_argv_takes_trusted_binary_not_fixed_path() {
    assert!(user_systemd_argv(
        &[b"/usr/lib64/systemd/systemd", b"--user", b"--deserialize=8"],
        trusted_fixture
    ));
    for argv in [
        // Not admitted by the trust check (user-owned or writable location).
        [b"/home/user/systemd".as_slice(), b"--user"],
        [b"/usr/local/lib/systemd/systemd".as_slice(), b"--user"],
        // Trusted file, wrong name: a shell cannot pass as the manager.
        [b"/opt/writable/bin/bash".as_slice(), b"--user"],
        // Non-normal paths never reach the trust check.
        [b"/usr/lib/systemd/../systemd/systemd".as_slice(), b"--user"],
        [b"/usr/lib//systemd/systemd".as_slice(), b"--user"],
        [b"/usr/lib/systemd/./systemd".as_slice(), b"--user"],
    ] {
        assert!(!user_systemd_argv(&argv, trusted_fixture), "{argv:?}");
    }
    assert!(
        !user_systemd_argv(&[b"/usr/lib/systemd/systemd", b"--user"], |_| false),
        "a fixed path is not trusted by itself"
    );
}

/// The production trust check refuses a `systemd` this user could write and,
/// where the host has one, admits the real user manager binary.
#[test]
fn service_epoch_user_systemd_binary_must_be_root_controlled() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let fixture = Fixture::new();
    let fake = fixture.directory.join("systemd");
    fs::write(&fake, b"#!/bin/false\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let fake = fake.as_os_str().as_bytes();
    assert!(!trusted_system_binary(fake));
    assert!(!user_systemd_argv(
        &[fake, b"--user"],
        trusted_system_binary
    ));
    assert!(parent_executable(std::process::id(), fake).is_err());
    for real in ["/usr/lib/systemd/systemd", "/lib/systemd/systemd"] {
        if Path::new(real).exists() {
            assert!(
                user_systemd_argv(&[real.as_bytes(), b"--user"], trusted_system_binary),
                "{real}"
            );
        }
    }
}

/// `/proc/PID/exe`, where readable, must be the file argv[0] names: this test
/// process (dumpable, same user) is not systemd, so its exe never matches.
#[test]
fn service_epoch_parent_executable_must_be_the_named_binary() {
    let real = ["/usr/lib/systemd/systemd", "/lib/systemd/systemd"]
        .into_iter()
        .find(|path| Path::new(path).exists());
    let Some(real) = real else {
        return;
    };
    let error = parent_executable(std::process::id(), real.as_bytes()).unwrap_err();
    assert!(
        format!("{error:#}").contains("not its trusted argv[0] binary"),
        "{error:#}"
    );
}

#[test]
fn service_epoch_parent_peer_socket_requires_private_owned_socket_without_symlink_adoption() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new();
    let parent = File::open(&fixture.directory).unwrap();
    let path = fixture.directory.join("private");
    fs::write(&path, b"not a socket").unwrap();
    let uid = rustix::process::geteuid().as_raw();
    assert!(
        private_socket(&parent, uid).is_err(),
        "ordinary file cannot authenticate systemd"
    );
    fs::remove_file(&path).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let pinned = private_socket(&parent, uid).unwrap();
    assert_eq!(
        pinned.metadata().unwrap().ino(),
        fs::symlink_metadata(&path).unwrap().ino()
    );
    assert!(
        private_socket(&parent, uid.saturating_add(1)).is_err(),
        "wrong socket owner refuses"
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o722)).unwrap();
    assert!(
        private_socket(&parent, uid).is_err(),
        "group/world socket permission refuses"
    );
    fs::rename(&path, fixture.directory.join("original")).unwrap();
    symlink("original", &path).unwrap();
    assert!(
        private_socket(&parent, uid).is_err(),
        "symlink must never become peer authority"
    );
    drop(listener);
}
