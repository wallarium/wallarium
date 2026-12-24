//! Live test of the contained-Web path on a real cgroup v2 hierarchy.
//! `tools/web_contained_probe.py` runs it as the main process of a transient
//! `Delegate=yes`, `DelegateSubgroup=manager` user unit; it never runs in a
//! plain test session (it is `#[ignore]` and needs the probe's state dir).
use super::{Scope, end_systemd_scope, systemd_group};
use crate::{
    cef_caps::LEAVING_LIMIT,
    cef_scope_limits::{ScopeLimits, ViewCount},
    sandbox::ScopeProfile,
};
use rustix::{
    event::{PollFd, PollFlags},
    process::{Pid, PidfdFlags},
    time::Timespec,
};
use std::{
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// The probe unit's service and its own membership beneath it.
fn probe_service() -> (String, String) {
    let own = unified(&read("/proc/self/cgroup"));
    let service = Path::new(&own)
        .parent()
        .expect("service parent")
        .to_str()
        .expect("UTF-8 service path")
        .to_owned();
    assert!(
        own.ends_with("/manager") && service.ends_with(".service"),
        "{own}"
    );
    (service, own)
}

fn unified(membership: &str) -> String {
    membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("unified cgroup membership")
        .to_owned()
}

/// The child's first command reads its own membership: the shell is the exact
/// process forked by `Command::spawn`, so this is where it already was when the
/// executed program started. It then leaves a grandchild and execs a sleeper.
const CHILD: &str = r#"IFS= read -r own < /proc/self/cgroup
printf '%s\n' "$own" > "$1/child.cgroup"
/bin/sleep 300 &
printf '%s\n' "$!" > "$1/grandchild.pid"
exec /bin/sleep 300"#;

#[test]
#[ignore = "ENV-only: run inside a delegated user unit by tools/web_contained_probe.py"]
fn live_contained_scope_admits_before_exec_kills_the_subtree_and_removes_the_group() {
    let state = std::env::var("WLR_WEB_CONTAINED_PROBE_STATE").expect("probe state directory");
    let state = Path::new(&state);
    let (service, own) = probe_service();

    let unit = crate::sandbox::new_unit().expect("browser scope name");
    let mut scope = Scope::create(&unit, ScopeProfile::SoftwareComposited, None)
        .expect("create contained scope");
    let group = format!("{service}/{unit}");
    let directory = Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
    assert!(directory.is_dir(), "{}", directory.display());
    let limits = serde_json::json!({
        "memory.max": read(directory.join("memory.max")).trim(),
        "memory.swap.max": read(directory.join("memory.swap.max")).trim(),
        "pids.max": read(directory.join("pids.max")).trim(),
        "memory.oom.group": read(directory.join("memory.oom.group")).trim(),
    });
    let one = ScopeProfile::SoftwareComposited.limits(ViewCount::ONE);
    assert_eq!(limits["memory.max"], one.memory_max.to_string());
    assert_eq!(limits["memory.swap.max"], "0");
    assert_eq!(limits["pids.max"], one.pids_max.to_string());
    assert_eq!(limits["memory.oom.group"], "1");

    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", CHILD, "sh"])
        .arg(state)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    scope.command(&mut command).expect("admit on exec");
    let mut child = command.spawn().expect("spawn contained child");
    let pid = child.id();
    // spawn() returns only after exec succeeded.
    let after_spawn = unified(&read(format!("/proc/{pid}/cgroup")));

    let pid_file = state.join("grandchild.pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&pid_file).is_ok_and(|text| text.ends_with('\n')) {
        assert!(
            Instant::now() < deadline,
            "child did not report its grandchild"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let first_command = unified(&read(state.join("child.cgroup")));
    let grandchild: i32 = read(&pid_file).trim().parse().expect("grandchild PID");
    let grandchild_cgroup = unified(&read(format!("/proc/{grandchild}/cgroup")));
    // Pin the grandchild before acting on it: its exit is observed by pidfd, not by a PID.
    let pidfd = rustix::process::pidfd_open(
        Pid::from_raw(grandchild).expect("positive PID"),
        PidfdFlags::empty(),
    )
    .expect("grandchild pidfd");
    assert_eq!(after_spawn, group, "child outside the group after exec");
    assert_eq!(
        first_command, group,
        "child outside the group at its first command"
    );
    assert_eq!(grandchild_cgroup, group, "grandchild outside the group");
    scope
        .verify(pid)
        .expect("membership and identity confirmed");
    let members: Vec<String> = read(directory.join("cgroup.procs"))
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        members.contains(&pid.to_string()) && members.contains(&grandchild.to_string()),
        "{members:?}"
    );
    let populated_before = read(directory.join("cgroup.events"));

    let began = Instant::now();
    scope.stop().expect("kill the group and remove it");
    let stop_ms = began.elapsed().as_millis();
    let status = child.wait().expect("reap contained child");
    let mut fds = [PollFd::new(&pidfd, PollFlags::IN)];
    let ready = rustix::event::poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        }),
    )
    .expect("poll grandchild pidfd");
    assert_eq!(status.signal(), Some(9), "child not killed: {status}");
    assert_eq!(ready, 1, "grandchild survived cgroup.kill");
    assert!(!directory.exists(), "group directory left behind");
    let service_dirs: Vec<String> =
        std::fs::read_dir(Path::new("/sys/fs/cgroup").join(service.trim_start_matches('/')))
            .expect("list service groups")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
    assert_eq!(service_dirs, ["manager"], "service subtree not clean");

    println!(
        "WLR_WEB_CONTAINED_PROBE {}",
        serde_json::json!({
            "service": service,
            "own": own,
            "group": group,
            "limits": limits,
            "child_pid": pid,
            "child_cgroup_after_spawn": after_spawn,
            "child_cgroup_first_command": first_command,
            "grandchild_pid": grandchild,
            "grandchild_cgroup": grandchild_cgroup,
            "populated_before_stop": populated_before.lines().find(|line| line.starts_with("populated ")),
            "child_status": format!("{status}"),
            "grandchild_exited": ready == 1,
            "stop_ms": stop_ms,
            "group_removed": !directory.exists(),
            "service_dirs_after": service_dirs,
        })
    );
}

/// The kernel files of a held contained group follow rewritten view limits;
/// swap and OOM policy stay as created.
#[test]
#[ignore = "ENV-only: run inside a delegated user unit by tools/web_contained_probe.py"]
fn live_contained_scope_rewrites_view_limits() {
    let (service, _) = probe_service();
    let profile = ScopeProfile::GpuComposited;
    let unit = crate::sandbox::new_unit().expect("browser scope name");
    let mut scope = Scope::create(&unit, profile, None).expect("create contained scope");
    let directory = Path::new("/sys/fs/cgroup")
        .join(service.trim_start_matches('/'))
        .join(&unit);
    let written = || ScopeLimits {
        memory_max: read(directory.join("memory.max"))
            .trim()
            .parse()
            .expect("memory.max"),
        pids_max: read(directory.join("pids.max"))
            .trim()
            .parse()
            .expect("pids.max"),
    };
    let one = profile.limits(ViewCount::ONE);
    assert_eq!(written(), one);
    let three = profile.limits(ViewCount::new(3).expect("three views"));
    scope.apply(three).expect("raise to three views");
    assert_eq!(written(), three);
    let usage = scope.usage().expect("usage of the empty group");
    assert_eq!(usage.pids_current, 0, "{usage:?}");
    scope.apply(one).expect("lower to one view");
    assert_eq!(written(), one);
    assert_eq!(read(directory.join("memory.swap.max")).trim(), "0");
    assert_eq!(read(directory.join("memory.oom.group")).trim(), "1");
    scope.stop().expect("remove the group");
    assert!(!directory.exists(), "group directory left behind");
    println!(
        "WLR_WEB_CONTAINED_PROBE {}",
        serde_json::json!({
            "group": format!("{service}/{unit}"),
            "one": [one.memory_max, one.pids_max],
            "three": [three.memory_max, three.pids_max],
        })
    );
}

/// The kernel wakes the wait for the end of a scope: a plain file of a fixture cannot
/// show that. What the scope holds ignores a polite stop.
#[test]
#[ignore = "requires a systemd user manager for a scope that stands in for a browser's"]
fn a_scope_is_ended_at_once_and_its_end_is_noticed() {
    let unit = format!("wlr-web-end-test-{}.scope", std::process::id());
    let mut child = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", &format!("--unit={unit}")])
        .args(["sh", "-c", "trap '' TERM; sleep 600 & sleep 600"])
        .spawn()
        .expect("systemd-run");
    let until = Instant::now() + LEAVING_LIMIT;
    while systemd_group(child.id(), &unit).is_err() {
        assert!(Instant::now() < until, "the scope started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let killed = Instant::now();
    end_systemd_scope(child.id(), &unit).expect("ended");
    assert!(
        killed.elapsed() < LEAVING_LIMIT / 2,
        "{:?}",
        killed.elapsed()
    );
    child.wait().expect("reaped");
    end_systemd_scope(child.id(), &unit).expect("nothing is left to end");
}
