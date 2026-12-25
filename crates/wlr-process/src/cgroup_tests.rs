//! Pure parsers and the descriptor-held removal path. Removal is exercised on a
//! private temporary directory that mimics a cgroup (`cgroup.events` files):
//! refusals happen before any `unlinkat`, so they need no cgroup2 or delegation.
use super::*;
use std::path::PathBuf;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-process-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("private scratch directory");
        Self(path)
    }
    fn open(&self) -> File {
        File::open(&self.0).expect("open scratch")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn events(path: &Path, text: &str) {
    std::fs::write(path.join("cgroup.events"), text).expect("fake cgroup.events");
}

#[test]
fn service_parent_accepts_only_a_delegated_manager_subgroup() {
    let parent = service_parent(
        "1:name=systemd:/legacy\n0::/user.slice/user@1000.service/app.slice/w.service/manager\n",
    )
    .expect("delegated manager");
    assert_eq!(
        parent,
        Path::new("/user.slice/user@1000.service/app.slice/w.service")
    );
    for membership in [
        "",
        "1:name=systemd:/x.service/manager\n",
        "0::/a.service/manager\n0::/b.service/manager\n",
        "0::a.service/manager\n",
        "0::/a.service/../b.service/manager\n",
        "0::/a.service/./manager\n",
        "0::/a.service//manager\n",
        "0::/a.service/manager/\n",
        "0::/\n",
        "0::/a.service/worker\n",
        "0::/a.slice/manager\n",
        "0::/.service/manager\n",
        "0::/manager\n",
        "0::/a.service/manager/\n0::/b\n",
    ] {
        assert!(
            matches!(service_parent(membership), Err(CgroupError::Topology(_))),
            "{membership:?}"
        );
    }
}

#[test]
fn member_path_requires_the_exact_leaf_of_one_canonical_membership() {
    let unit = "wlr-web-0123456789abcdef0123456789abcdef.scope";
    assert_eq!(
        member_path(
            &format!("0::/user.slice/user@1000.service/app.slice/{unit}\n"),
            unit
        )
        .expect("exact leaf"),
        Path::new(&format!("/user.slice/user@1000.service/app.slice/{unit}"))
    );
    for membership in [
        // A suffix match is a different unit.
        format!("0::/app.slice/foo-{unit}\n"),
        format!("0::/app.slice/x{unit}\n"),
        // The unit is an ancestor, not the process's own group.
        format!("0::/app.slice/{unit}/payload\n"),
        // Only the unified hierarchy counts, exactly once.
        format!("1:name=systemd:/app.slice/{unit}\n"),
        format!("0::/a/{unit}\n0::/b/{unit}\n"),
        // Canonical absolute text only.
        format!("0::app.slice/{unit}\n"),
        format!("0::/app.slice/./{unit}\n"),
        format!("0::/app.slice//{unit}\n"),
        format!("0::/app.slice/../{unit}\n"),
        format!("0::/app.slice/{unit}/\n"),
        String::new(),
    ] {
        assert!(member_path(&membership, unit).is_err(), "{membership:?}");
    }
    assert!(member_path("0::/a/b\n", "").is_err(), "empty name");
    assert!(member_path("0::/\n", "").is_err(), "hierarchy root");
}

#[test]
fn populated_is_strict() {
    assert!(!populated("populated 0\nfrozen 0\n").expect("empty"));
    assert!(populated("frozen 0\npopulated 1").expect("populated"));
    for text in [
        "",
        "frozen 0\n",
        "populated 0\npopulated 0\n",
        "populated 0\npopulated 1\n",
        "populated 2\n",
        "populated  0\n",
        "populated 0 \n",
        "populated -\n",
        "populated\n",
    ] {
        assert!(
            matches!(populated(text), Err(CgroupError::Malformed(_))),
            "{text:?}"
        );
    }
}

#[test]
fn group_names_are_plain_bounded_and_never_kernel_files() {
    for name in [
        "wlr-web-0123456789abcdef0123456789abcdef.scope",
        "worker-7-0011223344556677",
        "a",
        &"a".repeat(64),
    ] {
        assert!(valid_name(name), "{name}");
    }
    for name in [
        "",
        ".",
        "..",
        ".hidden",
        "-flag",
        "a/b",
        "../a",
        "a b",
        "a\nb",
        "manager",
        "cgroup.procs",
        "cgroup.kill",
        "é",
        &"a".repeat(65),
    ] {
        assert!(!valid_name(name), "{name:?}");
    }
}

#[test]
fn limits_request_exactly_the_controllers_they_write() {
    assert!(GroupLimits::default().controllers().is_empty());
    let browser = GroupLimits {
        memory_max: Some(1 << 30),
        swap_max: Some(0),
        pids_max: Some(128),
        oom_group: true,
    };
    assert_eq!(browser.controllers(), ["memory", "pids"]);
    let pids = GroupLimits {
        pids_max: Some(1),
        ..GroupLimits::default()
    };
    assert_eq!(pids.controllers(), ["pids"]);
    let oom = GroupLimits {
        oom_group: true,
        ..GroupLimits::default()
    };
    assert_eq!(oom.controllers(), ["memory"]);
}

#[test]
fn limits_are_written_to_the_held_group() {
    let scratch = Scratch::new("limits");
    let group = scratch.open();
    for name in [
        "memory.max",
        "memory.swap.max",
        "pids.max",
        "memory.oom.group",
    ] {
        // Kernel interface files are written without truncation; start empty.
        std::fs::write(scratch.0.join(name), "").expect("fake interface");
    }
    GroupLimits {
        memory_max: Some(1 << 30),
        swap_max: Some(0),
        pids_max: Some(128),
        oom_group: true,
    }
    .apply(&group)
    .expect("apply limits");
    for (name, value) in [
        ("memory.max", "1073741824"),
        ("memory.swap.max", "0"),
        ("pids.max", "128"),
        ("memory.oom.group", "1"),
    ] {
        assert_eq!(
            std::fs::read_to_string(scratch.0.join(name)).expect("read back"),
            value
        );
    }
}

/// A held group's limits change in place: unset fields keep their files.
#[test]
fn update_limits_rewrites_only_the_given_limits_of_a_held_group() {
    let scratch = Scratch::new("update-limits");
    std::fs::create_dir(scratch.0.join("g")).expect("group directory");
    for (name, value) in [
        ("memory.max", "1073741824"),
        ("memory.swap.max", "0"),
        ("pids.max", "128"),
        ("memory.oom.group", "1"),
    ] {
        std::fs::write(scratch.0.join("g").join(name), value).expect("fake interface");
    }
    let group = Group::pin(scratch.open(), "g").expect("group");
    group
        .update_limits(&GroupLimits {
            memory_max: Some(1_879_048_192),
            pids_max: Some(192),
            ..GroupLimits::default()
        })
        .expect("update limits");
    for (name, value) in [
        ("memory.max", "1879048192"),
        ("memory.swap.max", "0"),
        ("pids.max", "192"),
        ("memory.oom.group", "1"),
    ] {
        assert_eq!(
            std::fs::read_to_string(scratch.0.join("g").join(name)).expect("read back"),
            value,
            "{name}"
        );
    }
}

/// A nested browser group receives the delegated controllers and its limits.
#[test]
fn create_child_enables_controllers_and_applies_limits() {
    let scratch = Scratch::new("child-limits");
    let delegation = ServiceDelegation {
        service: scratch.open(),
        manager: scratch.open(),
    };
    let parent = scratch.0.join("web-1");
    std::fs::create_dir(&parent).unwrap();
    std::fs::write(scratch.0.join("cgroup.controllers"), "memory pids\n").unwrap();
    std::fs::write(scratch.0.join("cgroup.subtree_control"), "").unwrap();
    std::fs::write(parent.join("cgroup.controllers"), "memory\n").unwrap();
    std::fs::write(parent.join("cgroup.subtree_control"), "").unwrap();
    let group = Group::open_delegated(&delegation, "web-1").unwrap();
    let limits = GroupLimits {
        memory_max: Some(1 << 30),
        swap_max: Some(0),
        pids_max: Some(128),
        oom_group: true,
    };
    let child_path = parent.join("browser");
    let child = group
        .create_child_with("browser", &limits, |fd, name| {
            let child = Group::make(fd, name)?;
            // Supply the interfaces that mkdir generates on cgroup2.
            events(&child_path, "populated 0\n");
            for file in [
                "memory.max",
                "memory.swap.max",
                "pids.max",
                "memory.oom.group",
            ] {
                std::fs::write(child_path.join(file), "").unwrap();
            }
            Ok(child)
        })
        .unwrap();
    assert_eq!(child.parent_identity().unwrap(), group.identity());
    assert_eq!(
        std::fs::read_to_string(scratch.0.join("cgroup.subtree_control")).unwrap(),
        "+pids"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("cgroup.subtree_control")).unwrap(),
        "+memory +pids"
    );
    for (file, value) in [
        ("memory.max", "1073741824"),
        ("memory.swap.max", "0"),
        ("pids.max", "128"),
        ("memory.oom.group", "1"),
    ] {
        assert_eq!(
            std::fs::read_to_string(child_path.join(file)).unwrap(),
            value
        );
    }
}

/// A missing controller in the parent refuses creation before writing or making a child.
#[test]
fn create_child_refuses_controller_unavailable_in_parent() {
    let scratch = Scratch::new("child-controller");
    let group = Group::make(scratch.open(), "web-1").unwrap();
    let parent = scratch.0.join("web-1");
    std::fs::write(scratch.0.join("cgroup.controllers"), "memory\n").unwrap();
    std::fs::write(scratch.0.join("cgroup.subtree_control"), "").unwrap();
    std::fs::write(parent.join("cgroup.controllers"), "").unwrap();
    std::fs::write(parent.join("cgroup.subtree_control"), "").unwrap();
    let limits = GroupLimits {
        pids_max: Some(128),
        ..GroupLimits::default()
    };
    assert!(matches!(
        group.create_child("browser", &limits),
        Err(CgroupError::Topology(_))
    ));
    assert!(!parent.join("browser").exists());
    assert_eq!(
        std::fs::read_to_string(scratch.0.join("cgroup.subtree_control")).unwrap(),
        ""
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("cgroup.subtree_control")).unwrap(),
        ""
    );
}

/// Invalid names fail before any controller reads, directory creation, or opens.
#[test]
fn child_create_and_delegated_open_reject_invalid_names() {
    let scratch = Scratch::new("child-name");
    let group = Group::make(scratch.open(), "web-1").unwrap();
    let delegation = ServiceDelegation {
        service: scratch.open(),
        manager: scratch.open(),
    };
    let limits = GroupLimits {
        pids_max: Some(128),
        ..GroupLimits::default()
    };
    for name in [
        "..",
        "nested/browser",
        "manager",
        "cgroup.kill",
        &"a".repeat(65),
    ] {
        assert!(
            matches!(group.create_child(name, &limits), Err(CgroupError::Name)),
            "{name}"
        );
        assert!(
            matches!(
                Group::open_delegated(&delegation, name),
                Err(CgroupError::Name)
            ),
            "{name}"
        );
    }
}

#[test]
fn interface_symlinks_are_never_followed() {
    let scratch = Scratch::new("symlink");
    let group = Group::make(scratch.open(), "g").expect("make group");
    std::fs::write(scratch.0.join("target"), "populated 0\n").expect("target");
    std::os::unix::fs::symlink(scratch.0.join("target"), scratch.0.join("g/cgroup.events"))
        .expect("planted symlink");
    assert!(matches!(group.populated(), Err(CgroupError::Io(_))));
    assert!(matches!(
        group.open_read("../target"),
        Err(CgroupError::Malformed(_))
    ));
}

#[test]
fn removal_refuses_a_directory_substituted_after_create() {
    let scratch = Scratch::new("identity");
    let mut group = Group::make(scratch.open(), "g").expect("make group");
    events(&scratch.0.join("g"), "populated 0\n");
    std::fs::rename(scratch.0.join("g"), scratch.0.join("original")).expect("move away");
    std::fs::create_dir(scratch.0.join("g")).expect("substitute");
    events(&scratch.0.join("g"), "populated 0\n");
    assert!(matches!(
        group.remove_empty(),
        Err(CgroupError::IdentityChanged)
    ));
    assert!(matches!(
        group.confirm_member(std::process::id()),
        Err(CgroupError::IdentityChanged)
    ));
    assert!(scratch.0.join("g").is_dir() && scratch.0.join("original").is_dir());
}

#[test]
fn removal_refuses_a_replaced_name_that_is_a_symlink() {
    let scratch = Scratch::new("swap-link");
    let mut group = Group::make(scratch.open(), "g").expect("make group");
    events(&scratch.0.join("g"), "populated 0\n");
    std::fs::rename(scratch.0.join("g"), scratch.0.join("original")).expect("move away");
    std::os::unix::fs::symlink(scratch.0.join("original"), scratch.0.join("g")).expect("link");
    assert!(matches!(group.remove_empty(), Err(CgroupError::Io(_))));
    assert!(scratch.0.join("original").is_dir());
}

#[test]
fn removal_refuses_populated_or_unproven_subtrees() {
    let scratch = Scratch::new("populated");
    let mut group = Group::make(scratch.open(), "g").expect("make group");
    let root = scratch.0.join("g");
    assert!(matches!(group.remove_empty(), Err(CgroupError::Io(_))));
    events(&root, "populated 1\n");
    assert!(matches!(group.remove_empty(), Err(CgroupError::Populated)));
    events(&root, "populated 0\npopulated 0\n");
    assert!(matches!(
        group.remove_empty(),
        Err(CgroupError::Malformed(_))
    ));
    events(&root, "populated 0\n");
    std::fs::create_dir(root.join("child")).expect("nested group");
    events(&root.join("child"), "populated 1\n");
    assert!(matches!(group.remove_empty(), Err(CgroupError::Populated)));
    assert!(root.join("child").is_dir());
}

#[test]
fn removal_bounds_descendant_count_and_depth_before_unlinking() {
    let scratch = Scratch::new("bounds");
    let mut wide = Group::make(scratch.open(), "wide").expect("make group");
    let root = scratch.0.join("wide");
    events(&root, "populated 0\n");
    for index in 0..=MAX_GROUPS {
        let child = root.join(format!("c{index}"));
        std::fs::create_dir(&child).expect("child");
        events(&child, "populated 0\n");
    }
    assert!(matches!(wide.remove_empty(), Err(CgroupError::Bound(_))));
    assert_eq!(
        std::fs::read_dir(&root).expect("list").count(),
        MAX_GROUPS + 2,
        "nothing removed"
    );

    let mut deep = Group::make(scratch.open(), "deep").expect("make group");
    let mut level = scratch.0.join("deep");
    events(&level, "populated 0\n");
    for depth in 0..=MAX_DEPTH {
        level = level.join(format!("d{depth}"));
        std::fs::create_dir(&level).expect("nested");
        events(&level, "populated 0\n");
    }
    assert!(matches!(deep.remove_empty(), Err(CgroupError::Bound(_))));
    assert!(level.is_dir());
}

#[test]
fn service_group_count_is_bounded() {
    let scratch = Scratch::new("count");
    let service = scratch.open();
    for index in 0..MAX_GROUPS - 1 {
        std::fs::create_dir(scratch.0.join(format!("g{index}"))).expect("group");
    }
    std::fs::write(scratch.0.join("cgroup.procs"), "").expect("files are not groups");
    assert_eq!(
        subdirectories(&service, MAX_GROUPS - 1)
            .expect("at the bound")
            .len(),
        MAX_GROUPS - 1
    );
    std::fs::create_dir(scratch.0.join("one-more")).expect("group");
    assert!(matches!(
        subdirectories(&service, MAX_GROUPS - 1),
        Err(CgroupError::Bound(_))
    ));
}

#[test]
fn make_pins_the_new_directory_identity() {
    let scratch = Scratch::new("make");
    let group = Group::make(scratch.open(), "g").expect("make group");
    let stat = std::fs::symlink_metadata(scratch.0.join("g")).expect("stat");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(group.identity, (stat.dev(), stat.ino()));
    assert!(
        Group::make(scratch.open(), "g").is_err(),
        "exclusive create"
    );
}

/// A fake delegated service: `cgroup.type`/`cgroup.procs` in the service and
/// in `manager`, the caller listed in `manager`.
fn fake_service(scratch: &Scratch, service_procs: &str) -> File {
    let manager = scratch.0.join("manager");
    std::fs::create_dir(&manager).expect("manager subgroup");
    for directory in [&scratch.0, &manager] {
        std::fs::write(directory.join("cgroup.type"), "domain\n").expect("cgroup.type");
    }
    std::fs::write(scratch.0.join("cgroup.procs"), service_procs).expect("service procs");
    std::fs::write(scratch.0.join("cgroup.kill"), "").expect("service kill");
    std::fs::write(
        manager.join("cgroup.procs"),
        format!("1\n{}\n", std::process::id()),
    )
    .expect("manager procs");
    scratch.open()
}

#[test]
fn delegation_refuses_a_foreign_process_in_the_service() {
    let scratch = Scratch::new("exclusive");
    let delegation = ServiceDelegation::verify(fake_service(&scratch, "")).expect("exclusive");
    delegation.confirm_exclusive().expect("still exclusive");

    // A process appears in the service itself, outside manager.
    std::fs::write(scratch.0.join("cgroup.procs"), "4242\n").expect("foreign process");
    assert!(matches!(
        delegation.confirm_exclusive(),
        Err(CgroupError::Topology(
            "service has processes outside manager"
        ))
    ));
    assert!(matches!(
        ServiceDelegation::verify(scratch.open()),
        Err(CgroupError::Topology(
            "service has processes outside manager"
        ))
    ));
    // Whitespace alone is not a process.
    std::fs::write(scratch.0.join("cgroup.procs"), "\n").expect("empty again");
    delegation.confirm_exclusive().expect("empty service");

    // The caller left manager.
    std::fs::write(scratch.0.join("manager/cgroup.procs"), "1\n").expect("caller gone");
    assert!(matches!(
        delegation.confirm_exclusive(),
        Err(CgroupError::Topology(
            "caller is not in the manager subgroup"
        ))
    ));
    // An unreadable interface refuses too.
    std::fs::remove_file(scratch.0.join("cgroup.procs")).expect("interface gone");
    assert!(matches!(
        delegation.confirm_exclusive(),
        Err(CgroupError::Io(_))
    ));
}

#[test]
fn delegation_requires_writable_service_interfaces() {
    use std::os::unix::fs::PermissionsExt;
    for name in ["cgroup.kill", "cgroup.procs"] {
        let scratch = Scratch::new("writable");
        let service = fake_service(&scratch, "");
        let before = std::fs::read(scratch.0.join(name)).expect("interface");
        std::fs::set_permissions(scratch.0.join(name), std::fs::Permissions::from_mode(0o444))
            .expect("read-only interface");
        assert!(
            matches!(
                ServiceDelegation::verify(service),
                Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
            ),
            "{name}"
        );
        assert_eq!(
            std::fs::read(scratch.0.join(name)).expect("interface"),
            before,
            "qualification writes nothing"
        );
    }
}

#[test]
fn delegation_requires_plain_domains() {
    let scratch = Scratch::new("threaded");
    let service = fake_service(&scratch, "");
    std::fs::write(scratch.0.join("manager/cgroup.type"), "threaded\n").expect("threaded");
    assert!(matches!(
        ServiceDelegation::verify(service),
        Err(CgroupError::Topology(_))
    ));
}

#[test]
fn canonical_paths_are_exactly_kernel_text() {
    for path in ["/a", "/user.slice/user@1000.service/app.slice/x.scope"] {
        assert_eq!(canonical(path).expect(path), Path::new(path));
    }
    for path in [
        "", "/", "a", "a/b", "/a/", "//a", "/a//b", "/a/./b", "/a/../b", "/.",
    ] {
        assert!(
            matches!(canonical(path), Err(CgroupError::Topology(_))),
            "{path:?}"
        );
    }
}

#[test]
fn open_walks_the_hierarchy_without_following_links() {
    let scratch = Scratch::new("open");
    std::fs::create_dir_all(scratch.0.join("app.slice/unit.scope")).expect("nested group");
    let root = scratch.open();
    let group =
        Group::open_beneath(&root, Path::new("/app.slice/unit.scope")).expect("existing group");
    assert_eq!(group.name(), "unit.scope");
    let stat = std::fs::symlink_metadata(scratch.0.join("app.slice/unit.scope")).expect("stat");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(group.identity(), (stat.dev(), stat.ino()));

    // Absence is NotFound, so an offline check can tell "extinct" apart.
    assert!(matches!(
        Group::open_beneath(&root, Path::new("/app.slice/gone.scope")),
        Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::NotFound
    ));
    // A symlink as an intermediate component or as the leaf is refused.
    std::os::unix::fs::symlink(scratch.0.join("app.slice"), scratch.0.join("link.slice"))
        .expect("intermediate link");
    assert!(Group::open_beneath(&root, Path::new("/link.slice/unit.scope")).is_err());
    std::os::unix::fs::symlink(
        scratch.0.join("app.slice/unit.scope"),
        scratch.0.join("app.slice/alias.scope"),
    )
    .expect("leaf link");
    assert!(Group::open_beneath(&root, Path::new("/app.slice/alias.scope")).is_err());
    // The hierarchy root is not a group.
    assert!(matches!(
        Group::open_beneath(&root, Path::new("/")),
        Err(CgroupError::Topology(_))
    ));
    // The public entry refuses non-canonical text before any kernel access.
    assert!(matches!(
        Group::open("/app.slice/../unit.scope"),
        Err(CgroupError::Topology(_))
    ));
}

#[test]
fn opened_group_confirms_direct_membership_only() {
    let scratch = Scratch::new("member");
    std::fs::create_dir_all(scratch.0.join("unit.scope/payload")).expect("groups");
    let own = std::process::id();
    std::fs::write(scratch.0.join("unit.scope/cgroup.procs"), "7\n").expect("procs");
    std::fs::write(
        scratch.0.join("unit.scope/payload/cgroup.procs"),
        format!("{own}\n"),
    )
    .expect("nested procs");
    let group = Group::open_beneath(&scratch.open(), Path::new("/unit.scope")).expect("group");
    assert!(matches!(
        group.confirm_member(own),
        Err(CgroupError::Membership)
    ));
    std::fs::write(
        scratch.0.join("unit.scope/cgroup.procs"),
        format!("7\n{own}\n"),
    )
    .expect("direct member");
    group.confirm_member(own).expect("direct member");
    // `1` is not a prefix match of `17`.
    std::fs::write(scratch.0.join("unit.scope/cgroup.procs"), "17\n").expect("other pid");
    assert!(matches!(
        group.confirm_member(1),
        Err(CgroupError::Membership)
    ));
}

#[cfg(feature = "test-support")]
#[test]
fn fixtures_hold_plain_directories() {
    let scratch = Scratch::new("fixture");
    std::fs::create_dir(scratch.0.join("g")).expect("group directory");
    let delegation = ServiceDelegation::fixture(scratch.open(), scratch.open());
    let group = Group::fixture(scratch.open(), "g").expect("fixture group");
    assert_eq!(group.name(), "g");
    assert!(Group::fixture(scratch.open(), "missing").is_err());
    // No kernel interfaces: every check refuses instead of passing.
    assert!(delegation.confirm_exclusive().is_err());
    assert!(group.populated().is_err());
}

#[test]
fn admit_writes_the_pid_and_confirms_the_same_directory() {
    let scratch = Scratch::new("admit");
    std::fs::create_dir(scratch.0.join("g")).expect("group directory");
    // A plain file keeps what is written: the pid lands in the held group.
    std::fs::write(scratch.0.join("g/cgroup.procs"), "").expect("procs");
    let group = Group::pin(scratch.open(), "g").expect("group");
    group.admit(4242).expect("admitted");
    assert_eq!(
        std::fs::read_to_string(scratch.0.join("g/cgroup.procs")).expect("procs"),
        "4242\n"
    );
    // The name now names another directory listing the pid: membership is
    // never confirmed through a substitute.
    std::fs::rename(scratch.0.join("g"), scratch.0.join("old")).expect("move away");
    std::fs::create_dir(scratch.0.join("g")).expect("substitute");
    std::fs::write(scratch.0.join("g/cgroup.procs"), "4242\n").expect("procs");
    assert!(matches!(
        group.admit(4242),
        Err(CgroupError::IdentityChanged)
    ));
}

#[test]
fn child_is_none_only_when_absent() {
    let scratch = Scratch::new("child");
    std::fs::create_dir_all(scratch.0.join("app.slice/unit.service")).expect("groups");
    let parent = Group::pin(scratch.open(), "app.slice").expect("parent");
    let child = parent
        .child("unit.service")
        .expect("child")
        .expect("present");
    assert_eq!(child.name(), "unit.service");
    assert_eq!(
        child.parent_identity().expect("parent identity"),
        parent.identity()
    );
    assert!(parent.child("gone.service").expect("absent").is_none());
    for name in ["", ".", "..", "a/b"] {
        assert!(
            matches!(parent.child(name), Err(CgroupError::Name)),
            "{name:?}"
        );
    }
    std::os::unix::fs::symlink(
        scratch.0.join("app.slice/unit.service"),
        scratch.0.join("app.slice/alias.service"),
    )
    .expect("link");
    assert!(parent.child("alias.service").is_err());
}

#[test]
fn processes_walk_the_subtree_and_refuse_threaded_or_unbounded() {
    let scratch = Scratch::new("census");
    for (group, procs) in [("", "1\n"), ("a", ""), ("a/b", "2\n3\n"), ("c", "4\n")] {
        let path = scratch.0.join("s").join(group);
        std::fs::create_dir_all(&path).expect("group");
        std::fs::write(path.join("cgroup.type"), "domain\n").expect("type");
        std::fs::write(path.join("cgroup.procs"), procs).expect("procs");
    }
    let service = Group::pin(scratch.open(), "s").expect("service");
    let mut all = service.processes(4, 4).expect("census");
    all.sort_unstable();
    assert_eq!(all, [1, 2, 3, 4]);
    assert!(matches!(
        service.processes(3, 4),
        Err(CgroupError::Bound(_))
    ));
    assert!(matches!(
        service.processes(4, 3),
        Err(CgroupError::Bound(_))
    ));
    std::fs::write(scratch.0.join("s/a/b/cgroup.type"), "threaded\n").expect("threaded");
    assert!(matches!(
        service.processes(4, 4),
        Err(CgroupError::Topology(_))
    ));
    std::fs::write(scratch.0.join("s/a/b/cgroup.type"), "domain\n").expect("domain");
    std::fs::write(scratch.0.join("s/c/cgroup.procs"), "x\n").expect("garbage");
    assert!(matches!(
        service.processes(4, 4),
        Err(CgroupError::Malformed(_))
    ));
}

#[cfg(feature = "test-support")]
#[test]
fn a_fixture_is_removed_with_its_stand_in_interfaces() {
    let scratch = Scratch::new("fixture-remove");
    std::fs::create_dir(scratch.0.join("g")).expect("group directory");
    events(&scratch.0.join("g"), "populated 1\n");
    std::fs::write(scratch.0.join("g/cgroup.kill"), "").expect("kill");
    let mut group = Group::fixture(scratch.open(), "g").expect("fixture");
    assert!(matches!(group.remove_empty(), Err(CgroupError::Populated)));
    assert!(scratch.0.join("g/cgroup.kill").exists(), "nothing unlinked");
    events(&scratch.0.join("g"), "populated 0\n");
    group.remove_empty().expect("removed");
    assert!(!scratch.0.join("g").exists());
}

#[cfg(feature = "test-support")]
#[test]
fn the_wait_for_an_empty_group_ends_with_it_or_at_the_deadline() {
    let scratch = Scratch::new("wait-empty");
    let path = scratch.0.join("g");
    std::fs::create_dir(&path).expect("group directory");
    events(&path, "populated 1\nfrozen 0\n");
    let group = Group::fixture(scratch.open(), "g").expect("fixture");
    let limit = std::time::Duration::from_millis(30);
    assert!(!group.wait_empty(Instant::now() + limit).expect("waited"));
    let emptied = std::thread::spawn(move || {
        std::thread::sleep(limit);
        // In place, as the kernel changes it: a rewrite would show the reader an empty file.
        let events = std::fs::OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.events"))
            .expect("events");
        std::os::unix::fs::FileExt::write_all_at(&events, b"0", "populated ".len() as u64)
            .expect("changed");
    });
    let long = Instant::now() + std::time::Duration::from_secs(30);
    assert!(group.wait_empty(long).expect("waited"));
    emptied.join().expect("emptied");
    assert!(group.wait_empty(Instant::now()).expect("empty already"));
}
