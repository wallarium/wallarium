//! Durable contained-service history, never an output/PID adoption ledger.
use super::*;
use crate::config::{BOOT_STORE_FILE, SERVICE_EPOCH_FILE, SERVICE_EPOCH_MAX_BYTES};
use crate::service_supervisor::{self as supervisor, PinnedProcess, process};
use std::path::Component;

/// Version of the epoch record (decision `packaging/shared-execstop-unit-attestation`). 4 groups the installed files
/// (engine inode, launcher and unit text) under `owner.installed`, apart
/// from the service identity (decision `packaging/dead-epoch-file-change-not-recovery`).
const SCHEMA: u64 = 4;
const COVERAGE: &str = "actual-scene-shared-web-service-contained-v3";
const MAX_GROUPS: usize = 256;
const MAX_PROCESSES: usize = 512;

/// How the epoch admits one worker launch (decision `shared/epoch-covers-video`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Admission {
    /// A Scene or Video worker inside the service scope; the worker must
    /// dispatch exactly this kind (`Containment::Native`).
    Contained(wlr_content::ProjectKind),
    /// A Web worker under the delegated service: an independent launch or
    /// one group whose generation holds its browser scope (decision
    /// `shared/web-groups`); the worker dispatches only Web.
    Web,
    Unsupported,
}

/// Coverage codes of an epoch that no longer covers its service (decision
/// `shared/epoch-covers-video`): kebab-case, shown in `service_recovery.coverage` and in the Shared
/// ExecStop refusal.
const UNSUPPORTED_BACKEND: &str = "unsupported-backend";
const UNCONTAINED_LAUNCH: &str = "unsupported-uncontained-launch";

/// Kinds whose worker runs entirely inside the service cgroup (the held
/// generation scope of `manager_owned_scope` admits the same pair), so the
/// census proves their end like the manager's own.
fn contained_kind(kind: Option<wlr_content::ProjectKind>) -> bool {
    matches!(
        kind,
        Some(wlr_content::ProjectKind::Scene | wlr_content::ProjectKind::Video)
    )
}

/// How the manager's start-up restore (decision `manager/serve-starts-saved-intent`) treats the saved intent.
pub(crate) enum StartupApply {
    /// An ordinary Apply: every requested assignment becomes enabled.
    Ordinary,
    /// Nothing to start: answer with the current status.
    Hold,
    /// Only these saved-enabled outputs of an unchanged desired state start.
    Subset(BTreeSet<String>),
}

/// Which start the saved intent is decided for and how to handle an unproven Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupOrigin {
    /// After a recovered epoch, an unproven Store holds the launch.
    Recovered,
    /// On a clean start, an unproven Store leaves the requested document as the intent.
    Clean,
}

pub(crate) struct Epoch {
    record: Value,
    blocked: bool,
    startup_intent_held: bool,
    recovered_store: Option<Value>,
    startup_attempted: bool,
}
struct Current {
    owner: Value,
    _group: cgroup::Group,
    members: BTreeMap<u32, (u32, u64)>,
    prior_pid_absent: bool,
    unit: BTreeMap<String, String>,
}
/// Live members of the service group and its descendants, each with its
/// parent pid and start time.
fn census(group: &cgroup::Group) -> Result<BTreeMap<u32, (u32, u64)>> {
    let mut members = BTreeMap::new();
    for pid in group.processes(MAX_GROUPS, MAX_PROCESSES)? {
        if let Some(identity) = process(pid)? {
            members.insert(pid, identity);
        }
    }
    Ok(members)
}

fn absolute(text: String) -> Result<PathBuf> {
    let path = PathBuf::from(text);
    ensure!(
        path.is_absolute()
            && path
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
        "invalid proof path"
    );
    Ok(path)
}

fn command_property(value: &str, launcher: &Path, action: &str) -> bool {
    let Some(path) = launcher.to_str() else {
        return false;
    };
    value.matches("path=").count() == 1
        && value.contains(&format!("path={path} ;"))
        && value.contains(&format!("argv[]={path} {action} ;"))
        && value.contains("ignore_errors=no")
}
/// ExecStartPost must be absent (decision `manager/service-contract-no-execstartpost`): the manager restores its
/// saved intent at serve (707), so no unit command runs after it starts.
/// systemctl omits the property or shows it empty; both pin as empty.
fn start_post_policy(value: Option<&str>) -> Option<String> {
    match value {
        None | Some("") => Some(String::new()),
        Some(_) => None,
    }
}
/// The service launcher is accepted by contract, not by its text (decision
/// 618): ExecStart/ExecStop name it with serve/stop (`command_property`), there
/// is no ExecStartPost (708), and the file and every directory to it belong to this
/// user or root and are writable by nobody else. That it runs this engine is a
/// kernel fact checked in `Current::probe`: the manager is the unit's MainPID
/// and a child of the authenticated user-systemd, so the ExecStart process
/// exec'd into this executable. Quiesce is checked on the actual
/// peer process. Its bytes stay pinned as identity across epochs.
fn trusted_launcher(launcher: &Path) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    TrustedExecutable::verify_owned(launcher, uid)
        .context("service launcher is not a protected file of this user or root")?;
    Ok(())
}
// systemctl show omits these unset Exec* properties, including with --all.
// Only these forbidden optional hooks can be canonicalized from absence to empty.
const OPTIONAL_HOOKS: [&str; 4] = [
    "ExecStartPre",
    "ExecStopPost",
    "ExecCondition",
    "ExecReload",
];
fn normalize_optional_hooks(properties: &mut BTreeMap<String, String>) -> Result<()> {
    for key in OPTIONAL_HOOKS {
        ensure!(
            properties.get(key).is_none_or(String::is_empty),
            "unsupported configured service hook: {key}"
        );
    }
    for key in OPTIONAL_HOOKS {
        properties.entry(key.to_owned()).or_default();
    }
    Ok(())
}

/// Refuses a loaded unit whose properties the manager does not rely on
/// safely. Drop-ins are not a reason of their own: `systemctl show` reports
/// the properties with every drop-in applied, so one that changes what is
/// checked here is refused by that property, and distributions ship drop-ins
/// for all services (Fedora's `service.d/10-timeout-abort.conf`).
fn supported_policy(properties: &BTreeMap<String, String>) -> Result<()> {
    let get = |key: &str| {
        properties
            .get(key)
            .map(String::as_str)
            .with_context(|| format!("missing service {key}"))
    };
    ensure!(
        get("KillMode")? == "control-group"
            && supported_restart(get("Restart")?)
            && get("ExecStartPre")?.is_empty()
            && get("ExecStopPost")?.is_empty()
            && get("ExecCondition")?.is_empty()
            && get("ExecReload")?.is_empty()
            && matches!(get("Type")?, "notify" | "exec" | "simple"),
        "unsupported service admission policy"
    );
    Ok(())
}

impl Current {
    fn probe(store: &Store, directory: &Path, prior_pid: Option<u32>) -> Result<Self> {
        let pid = std::process::id();
        let (host_pid, start) = process(pid)
            .context("reading own process kernel parent/lifetime")?
            .context("own process missing")?;
        let host_start = process(host_pid)
            .context("reading user-systemd parent lifetime")?
            .context("user service manager missing")?
            .1;
        supervisor::attest_user_systemd_parent(
            &Lifetime {
                pid: host_pid,
                starttime: host_start,
            },
            &Lifetime {
                pid,
                starttime: start,
            },
        )?;
        let boot = wlr_host_env::boot_id().context("reading service boot identity")?;
        let mut path = cgroup::own_path().context("reading own unified service membership")?;
        let delegated = path.file_name().is_some_and(|name| name == "manager");
        if delegated {
            path = path
                .parent()
                .context("service parent missing")?
                .to_path_buf();
        }
        let unit = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("unit missing")?
            .to_owned();
        ensure!(
            unit.ends_with(".service")
                && unit
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "not an immediate ordinary service"
        );
        ensure!(
            path.to_str().is_some_and(supervisor::in_own_user_service),
            "not own user service"
        );
        let mut unit_state =
            supervisor::unit_properties(&unit, Instant::now() + supervisor::UNIT_QUERY_WAIT)
                .context("querying actual current-service unit policy")?;
        normalize_optional_hooks(&mut unit_state)?;
        let get = |key: &str| {
            unit_state
                .get(key)
                .map(String::as_str)
                .with_context(|| format!("missing service {key}"))
        };
        let invocation = supervisor::invocation_id().context("not a service invocation")?;
        ensure!(
            invocation.len() == 32
                && invocation.bytes().all(|b| b.is_ascii_hexdigit())
                && get("InvocationID")? == invocation
                && get("MainPID")? == pid.to_string()
                && get("Id")? == unit
                && get("ControlGroup")? == path.to_str().context("nonUTF8 cgroup")?,
            "current service identity mismatch"
        );
        supported_policy(&unit_state)?;
        ensure!(
            matches!(get("ActiveState")?, "active" | "activating")
                && matches!(get("SubState")?, "running" | "start" | "start-post"),
            "service is not starting/running"
        );
        ensure!(
            if delegated {
                get("Delegate")? == "yes" && get("DelegateSubgroup")? == "manager"
            } else {
                get("Delegate")? == "no" && get("DelegateSubgroup")?.is_empty()
            },
            "launcher membership and actual delegation policy differ"
        );
        let engine = supervisor::engine_executable()?;
        let start_property = get("ExecStart")?;
        let launcher = absolute(
            start_property
                .split("path=")
                .nth(1)
                .and_then(|s| s.split(" ;").next())
                .context("launcher property missing")?
                .to_owned(),
        )?;
        let start_post = start_post_policy(unit_state.get("ExecStartPost").map(String::as_str));
        ensure!(
            command_property(start_property, &launcher, "serve")
                && start_post.is_some()
                && command_property(get("ExecStop")?, &launcher, "stop"),
            "unsupported service launcher commands"
        );
        trusted_launcher(&launcher)?;
        let launcher_bytes =
            read_checked(&launcher, 65536).context("reading service launcher identity")?;
        let fragment = absolute(get("FragmentPath")?.to_owned())?;
        let fragment_bytes =
            read_checked(&fragment, 65536).context("reading current service fragment")?;
        let group = cgroup::Group::open(path.to_str().context("nonUTF8 cgroup")?)
            .context("pinning current kernel service cgroup")?;
        let parent = group
            .parent_identity()
            .context("reading held service cgroup parent identity")?;
        let group_identity = group.identity();
        let policy: BTreeMap<_, _> = [
            "Id",
            "KillMode",
            "Restart",
            "Type",
            "Delegate",
            "DelegateSubgroup",
            "FragmentPath",
            "ExecStart",
            "ExecStartPre",
            "ExecStartPost",
            "ExecStop",
            "ExecStopPost",
            "ExecCondition",
            "ExecReload",
        ]
        .into_iter()
        .map(|key| {
            // systemctl includes invocation-dependent PID/timestamps in Exec*
            // values. Pin the already-validated command, never those outcomes.
            let value = match key {
                "ExecStart" => format!("{} serve", launcher.display()),
                "ExecStartPost" => start_post.clone().unwrap_or_default(),
                "ExecStop" => format!("{} stop", launcher.display()),
                _ => get(key)?.to_owned(),
            };
            Ok((key.to_owned(), value))
        })
        .collect::<Result<_>>()?;
        let owner = json!({"boot":boot,"unit":unit,"invocation":invocation,"manager":{"pid":pid,"starttime":start},"host":{"pid":host_pid,"starttime":host_start},"cgroup":path,"parent":[parent.0,parent.1],"group":[group_identity.0,group_identity.1],"store":store.service_identity()?,"directory":directory,"policy":policy,"launcher":launcher,"installed":{"engine":[engine.dev(),engine.ino(),engine.len(),engine.ctime(),engine.ctime_nsec()],"fragment_bytes":String::from_utf8(fragment_bytes)?,"launcher_bytes":String::from_utf8(launcher_bytes)?}});
        let members = census(&group).context("censusing recursive current service membership")?;
        let prior_pid_absent = match prior_pid {
            Some(pid) => process_start(pid)?.is_none(),
            None => true,
        };
        let context = Self {
            owner,
            _group: group,
            members,
            prior_pid_absent,
            unit: unit_state,
        };
        context.permits_only_startup(&context.members)?;
        Ok(context)
    }
    fn permits_only_startup(&self, members: &BTreeMap<u32, (u32, u64)>) -> Result<()> {
        let manager = lifetime(&self.owner["manager"])?;
        ensure!(
            members
                .get(&manager.pid)
                .is_some_and(|p| p.1 == manager.starttime),
            "new manager membership changed"
        );
        let control: u32 = self
            .unit
            .get("ControlPID")
            .context("control PID missing")?
            .parse()?;
        // Without ExecStartPost (decision `manager/service-contract-no-execstartpost`) no unit command runs while the
        // manager starts: any control process is unknown.
        ensure!(control == 0, "unknown service control helper");
        validate_startup_members(members, manager.pid, manager.starttime, control)
    }
}
fn validate_startup_members(
    members: &BTreeMap<u32, (u32, u64)>,
    manager: u32,
    start: u64,
    control: u32,
) -> Result<()> {
    ensure!(
        members.get(&manager).is_some_and(|entry| entry.1 == start),
        "new manager membership changed"
    );
    ensure!(control != manager, "ambiguous control helper identity");
    for (&pid, &(_, born)) in members {
        if pid == manager {
            continue;
        }
        ensure!(born >= start, "old service member survives");
        let mut cursor = pid;
        let mut seen = BTreeSet::new();
        while cursor != control || control == 0 {
            ensure!(
                cursor != manager && seen.insert(cursor),
                "unknown service member ancestry"
            );
            cursor = members
                .get(&cursor)
                .context("unconfirmed service ancestor")?
                .0;
            ensure!(cursor != 0, "unconfirmed service ancestor");
        }
    }
    Ok(())
}
fn matches_store(record: &Value, document: &Value) -> bool {
    record["stores"].as_array().is_some_and(|values| {
        !values.is_empty() && values.len() <= 2 && values.iter().any(|value| value == document)
    })
}
/// Installed files a package upgrade replaces in place (decision `packaging/dead-epoch-file-change-not-recovery`): the
/// engine inode, the launcher text and the unit text, `owner.installed`. A
/// change here alone is an upgrade, not a different service.
const INSTALLED: [&str; 3] = ["engine", "launcher_bytes", "fragment_bytes"];

/// Whether two loaded units run and stop the service alike. How systemd learns
/// that the start is over (`Type=`) says nothing about whose processes were
/// there or whether they are gone, and an update of the unit may change it.
fn same_policy(old: &Value, now: &Value) -> bool {
    let without_type = |policy: &Value| {
        let mut policy = policy.as_object()?.clone();
        policy.remove("Type");
        Some(policy)
    };
    without_type(old).is_some_and(|old| without_type(now) == Some(old))
}

/// Checks that the prior epoch belongs to this very service and that its
/// kernel scope is extinct. Returns the installed files that changed since
/// (empty: ordinary crash recovery). Every other identity key must be equal;
/// the extinction proof is the same with or without an upgrade, so a live
/// old process refuses both.
fn validate_prior(
    record: &Value,
    current: &Current,
    document: &Value,
    members: &BTreeMap<u32, (u32, u64)>,
) -> Result<Vec<&'static str>> {
    ensure!(
        record["version"] == SCHEMA
            && record["coverage"] == COVERAGE
            && matches_store(record, document),
        "missing/unconfirmed service epoch coverage or Store binding"
    );
    let old = &record["owner"];
    let now = &current.owner;
    for key in [
        "boot",
        "unit",
        "host",
        "cgroup",
        "parent",
        "store",
        "directory",
        "launcher",
    ] {
        ensure!(
            old.get(key).is_some() && old[key] == now[key],
            "service epoch identity changed: {key}"
        );
    }
    ensure!(
        same_policy(&old["policy"], &now["policy"]),
        "service epoch identity changed: policy"
    );
    let mut changed = Vec::new();
    for key in INSTALLED {
        ensure!(
            old["installed"].get(key).is_some(),
            "service epoch identity missing: {key}"
        );
        if old["installed"][key] != now["installed"][key] {
            changed.push(key);
        }
    }
    prior_extinct(old, current, members).with_context(|| {
        if changed.is_empty() {
            String::from("prior service epoch is not proven extinct")
        } else {
            format!(
                "service epoch identity changed: {} (updated in place), and the prior epoch is not proven extinct",
                changed.join(", ")
            )
        }
    })?;
    Ok(changed)
}

/// Census proof that no process of the prior epoch is alive: the epoch
/// saves the old manager's lifetime and its kernel scope (`group`, the
/// service cgroup's device/inode). A new scope inode means the kernel removed
/// the old cgroup, which it does only once it holds no process; the old
/// manager PID names no process now (a reused PID refuses too); and every
/// member of the new scope was born after the new manager, a descendant of it
/// or of the current control process.
fn prior_extinct(
    old: &Value,
    current: &Current,
    members: &BTreeMap<u32, (u32, u64)>,
) -> Result<()> {
    let now = &current.owner;
    ensure!(
        old["invocation"]
            .as_str()
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && old["invocation"] != now["invocation"],
        "same/unknown service invocation cannot be recovered"
    );
    ensure!(
        old["group"]
            .as_array()
            .is_some_and(|pair| pair.len() == 2
                && pair.iter().all(|id| id.as_u64().is_some_and(|id| id > 0))),
        "old service kernel scope identity missing"
    );
    ensure!(
        old["group"] != now["group"],
        "prior kernel service scope was not removed/recreated"
    );
    let previous = lifetime(&old["manager"])?;
    let next = lifetime(&now["manager"])?;
    ensure!(
        previous.pid != next.pid && previous.starttime < next.starttime && current.prior_pid_absent,
        "prior manager remains live or PID was reused"
    );
    validate_startup_members(
        members,
        next.pid,
        next.starttime,
        current
            .unit
            .get("ControlPID")
            .context("control PID missing")?
            .parse()?,
    )
}
fn validate_execstop_identity(
    owner: &Value,
    state: &BTreeMap<String, String>,
    peer: (u32, u32),
    uid: u32,
) -> Result<()> {
    let manager = lifetime(&owner["manager"])?;
    ensure!(
        peer.1 == uid
            && peer.0 != manager.pid
            && peer.0 != 0
            && state.get("InvocationID").map(String::as_str) == owner["invocation"].as_str()
            && state.get("MainPID").and_then(|pid| pid.parse::<u32>().ok()) == Some(manager.pid)
            && state
                .get("ControlPID")
                .and_then(|pid| pid.parse::<u32>().ok())
                == Some(peer.0)
            && state.get("ActiveState").map(String::as_str) == Some("deactivating")
            && state.get("SubState").map(String::as_str) == Some("stop"),
        "Shared quiesce requires the actual current service ExecStop peer"
    );
    Ok(())
}

/// What differs between the installed files the epoch saw at start and
/// those on disk at ExecStop (decision `packaging/shared-execstop-unit-attestation`): diagnostics only. `None` when
/// nothing changed. With NeedDaemonReload=yes systemd still runs the loaded
/// (old) unit definition, which is what the stop was attested against.
fn installed_drift(
    installed: &Value,
    launcher_text: &str,
    fragment_text: Option<&str>,
    need_reload: Option<&str>,
) -> Option<String> {
    let mut changed = Vec::new();
    if installed["launcher_bytes"].as_str() != Some(launcher_text) {
        changed.push("launcher text");
    }
    if fragment_text.is_none() || installed["fragment_bytes"].as_str() != fragment_text {
        changed.push("unit file");
    }
    let reload = need_reload == Some("yes");
    (!changed.is_empty() || reload).then(|| {
        format!(
            "installed files changed since start ({}); NeedDaemonReload={}; attested by the loaded unit properties and the trusted launcher",
            if changed.is_empty() { "none".to_owned() } else { changed.join(", ") },
            need_reload.unwrap_or("unknown")
        )
    })
}

/// Whether the launcher text names `path` as a whole word: delimited by
/// the start or end of the text, whitespace, a quote, `=` or `;`.
fn launcher_names(text: &str, path: &str) -> bool {
    let delimiter = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '=' | ';');
    !path.is_empty()
        && text.match_indices(path).any(|(at, _)| {
            text[..at].chars().next_back().is_none_or(delimiter)
                && text[at + path.len()..].chars().next().is_none_or(delimiter)
        })
}

/// The Shared ExecStop client (decision `packaging/dead-epoch-file-change-not-recovery`). It is the engine the attested
/// launcher names, not necessarily the inode the running manager was started
/// from: a package upgrade renames a new engine over the old one while the
/// manager runs, and the next `stop` runs the new file. Accepted when its
/// `argv[0]` is an absolute normal path that the launcher text (or the
/// ExecStop path itself) names, that path is a protected file by the
/// trusted-executable rules (owned by this user or root, no group/other write
/// on the file or any directory, `TrustedExecutable::verify_owned`), the
/// client process executes exactly that file (same device and inode), and the
/// command is exactly `manager quiesce --state-dir <Store directory>`. Peer,
/// PID, unit and ControlPID checks stay with the caller.
fn quiesce_client(
    launcher: &Path,
    launcher_text: &str,
    directory: &str,
    args: &[&[u8]],
    client: &fs::Metadata,
    uid: u32,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    ensure!(
        args.len() == 5
            && args[1] == b"manager"
            && args[2] == b"quiesce"
            && args[3] == b"--state-dir"
            && args[4] == directory.as_bytes(),
        "ExecStop client is not the exact supported quiesce command"
    );
    let path = std::str::from_utf8(args[0])
        .ok()
        .and_then(|path| absolute(path.to_owned()).ok())
        .context("ExecStop client path is not absolute and normal")?;
    let text = path.to_str().context("ExecStop client path is not UTF-8")?;
    ensure!(
        path == launcher || launcher_names(launcher_text, text),
        "ExecStop client is not the engine the service launcher names"
    );
    let trusted =
        TrustedExecutable::verify_owned(Path::new(std::ffi::OsStr::from_bytes(args[0])), uid)
            .context("ExecStop client is not a protected file of this user or root")?;
    let named = fs::metadata(trusted.target()).context("reading ExecStop client executable")?;
    ensure!(
        (client.dev(), client.ino()) == (named.dev(), named.ino()),
        "ExecStop client does not execute the file its path names"
    );
    Ok(())
}

impl Epoch {
    pub(crate) fn authorize_shared_execstop(
        &self,
        store: &Store,
        stream: &UnixStream,
    ) -> Result<()> {
        let deadline = Instant::now() + supervisor::UNIT_QUERY_WAIT;
        self.execstop_coverage()?;
        let owner = &self.record["owner"];
        ensure!(
            owner["store"] == json!(store.service_identity()?),
            "ExecStop Store writer identity changed"
        );
        let unit = owner["unit"]
            .as_str()
            .context("missing current service unit")?;
        let mut state = supervisor::unit_properties(unit, deadline)
            .context("querying current ExecStop service")?;
        normalize_optional_hooks(&mut state)?;
        let peer = crate::control_transport::peer_credentials(stream)?;
        let uid = rustix::process::geteuid().as_raw();
        validate_execstop_identity(
            owner,
            &state,
            (peer.pid.as_raw_pid() as u32, peer.uid.as_raw()),
            uid,
        )?;
        let pinned = PinnedProcess::pin(peer.pid)?.context("ExecStop peer missing")?;
        let peer_pid = peer.pid.as_raw_pid() as u32;
        let manager = lifetime(&owner["manager"])?;
        ensure!(
            manager.pid == std::process::id()
                && process(manager.pid)?.is_some_and(|identity| identity.1 == manager.starttime),
            "ExecStop manager lifetime changed"
        );
        let launcher = absolute(
            owner["launcher"]
                .as_str()
                .context("missing launcher")?
                .to_owned(),
        )?;
        for (key, expected) in owner["policy"]
            .as_object()
            .context("missing attested service policy")?
        {
            // An update may have replaced it while the service ran ([`same_policy`]).
            if key == "Type" {
                continue;
            }
            if key == "ExecStartPost" {
                let observed = start_post_policy(state.get(key).map(String::as_str));
                ensure!(
                    observed.is_some() && observed.as_deref() == expected.as_str(),
                    "ExecStop service policy changed: {key}"
                );
                continue;
            }
            let observed = state
                .get(key)
                .with_context(|| format!("missing ExecStop property {key}"))?;
            let valid = match key.as_str() {
                "ExecStart" => command_property(observed, &launcher, "serve"),
                "ExecStop" => command_property(observed, &launcher, "stop"),
                _ => expected.as_str() == Some(observed.as_str()),
            };
            ensure!(valid, "ExecStop service policy changed: {key}");
        }
        ensure!(
            state.get("ControlGroup").map(String::as_str) == owner["cgroup"].as_str(),
            "ExecStop service cgroup changed"
        );
        // Decision `packaging/shared-execstop-unit-attestation`: the unit is attested by the properties systemd has
        // loaded (the policy loop above: Exec*, Delegate, Restart, KillMode,
        // FragmentPath), which is what it executes with every drop-in
        // applied, also with NeedDaemonReload=yes; the launcher by the trust rules, read now.
        // Their file bytes are identity for diagnostics, never a refusal.
        trusted_launcher(&launcher)?;
        let launcher_text = String::from_utf8(read_checked(&launcher, 65536)?)
            .context("service launcher is not UTF-8")?;
        let fragment_text = owner["policy"]["FragmentPath"]
            .as_str()
            .and_then(|path| absolute(path.to_owned()).ok())
            .and_then(|path| read_checked(&path, 65536).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if let Some(drift) = installed_drift(
            &owner["installed"],
            &launcher_text,
            fragment_text.as_deref(),
            state.get("NeedDaemonReload").map(String::as_str),
        ) {
            eprintln!("manager: Shared ExecStop: {drift}");
        }
        let client = pinned.executable()?;
        let argv = pinned.command_line()?;
        let args: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        quiesce_client(
            &launcher,
            &launcher_text,
            owner["directory"]
                .as_str()
                .context("missing Store directory")?,
            &args,
            &client,
            uid,
        )?;
        let document: Value =
            serde_json::from_slice(&store.read()?.context("Shared ExecStop Store missing")?)?;
        ensure!(
            matches_store(&self.record, &document),
            "ExecStop Store is not attested to this epoch"
        );
        ensure!(pinned.unchanged()?, "ExecStop peer lifetime changed");
        validate_execstop_identity(
            owner,
            &supervisor::unit_properties(unit, deadline)?,
            (peer_pid, uid),
            uid,
        )
    }
    /// The epoch half of the Shared ExecStop attestation: the epoch still
    /// covers every launch of this service and the unit delegates the
    /// manager subgroup. A refusal names a kebab-case code (decision `shared/epoch-covers-video`).
    pub(crate) fn execstop_coverage(&self) -> Result<()> {
        let refuse = |code: &str, reason: &str| {
            anyhow::anyhow!("Shared ExecStop service attestation unavailable: {code}: {reason}")
        };
        if self.blocked {
            return Err(refuse(
                "service-epoch-durability-unknown",
                "a service epoch write was not confirmed durable",
            ));
        }
        if self.record["coverage"] != COVERAGE {
            let code = self.record["coverage"]
                .as_str()
                .unwrap_or("unsupported-service");
            let reason = self.record["unsupported_reason"]
                .as_str()
                .unwrap_or("the epoch does not cover this service");
            return Err(refuse(code, reason));
        }
        if !self.delegated() {
            return Err(refuse(
                "unsupported-undelegated-service",
                "the unit does not delegate the manager subgroup",
            ));
        }
        Ok(())
    }
    fn delegated(&self) -> bool {
        self.record["owner"]["policy"]["Delegate"] == "yes"
            && self.record["owner"]["policy"]["DelegateSubgroup"] == "manager"
    }
    /// The start-up probe attested this service and its census: every process
    /// in the service cgroup was born after this manager.
    pub(crate) fn previous_processes_gone(&self) -> bool {
        !self.record["owner"].is_null()
    }
    pub(crate) fn recovered_previous(&self) -> bool {
        self.record["recovered_previous"] == true
    }
    /// The manager's own start-up restore after a recovered epoch (decision
    /// 707): the exactly-once decision on the recovered Store that an attested
    /// ExecStartPost apply used to carry.
    pub(crate) fn recovered_restore(
        &mut self,
        store: &Store,
        config: &Value,
    ) -> Result<StartupApply> {
        let current = store
            .read()?
            .map(|bytes| serde_json::from_slice::<Value>(&bytes))
            .transpose()?;
        Ok(self.consume_startup_apply(current.as_ref(), config))
    }
    fn consume_startup_apply(&mut self, current: Option<&Value>, config: &Value) -> StartupApply {
        let available = !self.blocked && !self.startup_attempted;
        self.startup_attempted = true;
        let decision = match self.recovered_store.as_ref() {
            Some(saved) if available && current == Some(saved) => {
                startup_decision(saved, config, StartupOrigin::Recovered)
            }
            _ => StartupApply::Hold,
        };
        self.startup_intent_held = matches!(decision, StartupApply::Hold);
        decision
    }
    pub(crate) fn status(&self) -> Value {
        json!({"automatic_supported":self.record["coverage"] == COVERAGE && !self.blocked,
            "coverage":self.record["coverage"], "durability_unknown":self.blocked,
            "unsupported_reason":self.record["unsupported_reason"],
            "previous_scope_extinct":self.record["recovered_previous"] == true,
            // Decision `packaging/dead-epoch-file-change-not-recovery`: installed files that changed under the prior,
            // extinct epoch (it closed clean); null without an update.
            "previous_updated_in_place":self.record.get("updated_in_place").cloned().unwrap_or(Value::Null),
            "previous_clean_ack":null,"startup_intent_held":self.startup_intent_held,"startup_apply":"exact-recovered-intent-once; supported-Shared-enabled-subset-only"})
    }
    fn write(&mut self, store: &Store) -> Result<()> {
        ensure!(!self.blocked, "service epoch durability is unconfirmed");
        let result = (|| -> Result<()> {
            if !self.record["owner"].is_null() {
                ensure!(
                    self.record["owner"]["store"] == json!(store.service_identity()?),
                    "Store writer identity changed"
                );
            }
            match store.replace_service_epoch(&serde_json::to_vec(&self.record)?)? {
                Durability::Durable => Ok(()),
                Durability::VisibleNotSynced(reason) => {
                    bail!("service epoch durability is unconfirmed: {reason}")
                }
            }
        })();
        if result.is_err() {
            self.blocked = true;
        }
        result
    }
    pub(crate) fn prepare_store(&mut self, store: &Store, next: &Value) -> Result<()> {
        ensure!(!self.blocked, "service epoch write previously failed");
        self.startup_attempted = true;
        let previous = store
            .read()?
            .map(|bytes| serde_json::from_slice::<Value>(&bytes))
            .transpose()?
            .unwrap_or(Value::Null);
        // Both adjacent atomic Store values are covered before publishing next.
        // These owned snapshots close the crash window between the two files.
        self.record["stores"] = json!([previous, next]);
        self.write(store)
    }
    /// `generation_scoped`: the launch's generation holds its own scope, which
    /// proves the generation's end (the root's for Scene/Video, the browser's
    /// for Web).
    pub(crate) fn admit(
        &mut self,
        store: &Store,
        assignment: &Assignment,
        message: &Value,
        generation_scoped: bool,
    ) -> Result<Admission> {
        ensure!(
            !self.blocked,
            "service epoch admission blocked by durability failure"
        );
        if self.record["coverage"] != COVERAGE {
            return Ok(Admission::Unsupported);
        }
        let config = RuntimeConfig::parse_plan(&serde_json::to_vec(&message["config"])?)?;
        let contained = match &config {
            RuntimeConfig::Independent(_) => true,
            RuntimeConfig::Shared(config) => {
                let plan = config.plan()?;
                self.delegated()
                    && plan.groups.len() == 1
                    && plan.independent.is_empty()
                    && generation_scoped
                    && message["shared_group"].as_str() == Some(plan.groups[0].id.as_str())
            }
        };
        let kind = crate::project_selection::resolve(&assignment.project, &assignment.dependencies)
            .ok()
            .map(|project| project.project().kind());
        // Web: an independent launch, or one group whose generation holds its
        // browser scope (decision `shared/web-groups`), under delegation.
        if contained && kind == Some(wlr_content::ProjectKind::Web) && self.delegated() {
            return Ok(Admission::Web);
        }
        self.admit_class(store, contained, kind)
    }
    /// Admits a Scene or Video launch inside the service scope; anything else
    /// durably ends the epoch's coverage before the launch, with a code and
    /// reason (decision `shared/epoch-covers-video`). Coverage never returns within the epoch.
    fn admit_class(
        &mut self,
        store: &Store,
        contained: bool,
        kind: Option<wlr_content::ProjectKind>,
    ) -> Result<Admission> {
        ensure!(
            !self.blocked,
            "service epoch admission blocked by durability failure"
        );
        if self.record["coverage"] != COVERAGE {
            return Ok(Admission::Unsupported);
        }
        let (code, reason) = match kind {
            Some(kind) if contained && contained_kind(Some(kind)) => {
                return Ok(Admission::Contained(kind));
            }
            _ if !contained => (
                UNCONTAINED_LAUNCH,
                String::from(
                    "a Shared launch outside one delegated group scope (no delegation, fence or matching group)",
                ),
            ),
            Some(kind) => (
                UNSUPPORTED_BACKEND,
                format!("{kind:?} wallpapers have no contained service launch path"),
            ),
            None => (
                UNSUPPORTED_BACKEND,
                String::from("the project kind could not be resolved"),
            ),
        };
        self.record["coverage"] = json!(code);
        self.record["unsupported_reason"] = json!(reason);
        self.write(store)?;
        Ok(Admission::Unsupported)
    }
}

/// Decides which saved-enabled outputs to start when the Store proves the requested intent.
/// `origin` determines the fallback for an invalid Store or a different desired state
/// (decisions `manager/startup-replay-skips-user-stopped` and `manager/serve-starts-saved-intent`).
pub(crate) fn startup_decision(
    saved: &Value,
    requested: &Value,
    origin: StartupOrigin,
) -> StartupApply {
    (|| -> Result<StartupApply> {
        let saved = crate::config::recovery_state(&serde_json::to_vec(saved)?)?;
        let desired = RuntimeConfig::parse_saved(&serde_json::to_vec(&saved["desired"])?)?;
        let requested = RuntimeConfig::parse_saved(&serde_json::to_vec(requested)?)?;
        ensure!(
            desired.encode()? == requested.encode()?,
            "saved desired state differs from the request"
        );
        let enabled: BTreeSet<&str> = saved["enabled"]
            .as_array()
            .context("missing enabled")?
            .iter()
            .map(|value| value.as_str().context("invalid enabled member"))
            .collect::<Result<_>>()?;
        let all: BTreeSet<&str> = desired
            .assignments()
            .iter()
            .map(|assignment| assignment.output.as_str())
            .collect();
        Ok(if enabled.is_empty() {
            StartupApply::Hold
        } else if enabled == all {
            StartupApply::Ordinary
        } else {
            StartupApply::Subset(enabled.into_iter().map(str::to_owned).collect())
        })
    })()
    .unwrap_or(match origin {
        StartupOrigin::Recovered => StartupApply::Hold,
        StartupOrigin::Clean => StartupApply::Ordinary,
    })
}

/// On a clean start, follows [`startup_decision`] when a Store exists.
/// A first start applies all requested assignments.
pub(crate) fn saved_intent_decision(saved: Option<&Value>, requested: &Value) -> StartupApply {
    match saved {
        Some(saved) => startup_decision(saved, requested, StartupOrigin::Clean),
        None => StartupApply::Ordinary,
    }
}

pub(crate) fn bootstrap(store: &Store, directory: &Path) -> Result<Epoch> {
    bootstrap_with(store, directory, |prior_pid| {
        Current::probe(store, directory, prior_pid)
    })
}
fn bootstrap_with(
    store: &Store,
    directory: &Path,
    mut probe: impl FnMut(Option<u32>) -> Result<Current>,
) -> Result<Epoch> {
    let document = store
        .read()?
        .map(|bytes| serde_json::from_slice::<Value>(&bytes))
        .transpose()?
        .unwrap_or(Value::Null);
    let previous = store.read_current_state(
        SERVICE_EPOCH_FILE,
        SERVICE_EPOCH_MAX_BYTES,
        "version",
        SCHEMA,
    )?;
    let dirty = document.get("runtime_active").and_then(Value::as_bool) == Some(true);
    // Recovery itself has a two-file crash window. Its exact clean checkpoint
    // keeps the subset intent reserved until some later Store revision commits.
    let pending_replay = previous.as_ref().is_some_and(|record| {
        document["revision"]
            .as_u64()
            .is_some_and(|revision| record["startup_replay_revision"].as_u64() == Some(revision))
    });
    let recovering = dirty || pending_replay;
    let prior_pid = previous
        .as_ref()
        .and_then(|p| p["owner"]["manager"]["pid"].as_u64())
        .and_then(|pid| u32::try_from(pid).ok());
    let current = probe(prior_pid);
    let mut unsupported_reason = None;
    let mut updated: Option<Vec<&'static str>> = None;
    let current = if recovering {
        let recovery = (|| -> Result<Current> {
            let current =
                current.context("unclean Store requires supported current-service authority")?;
            let previous = previous
                .as_ref()
                .context("old manager has no durable service epoch; automatic recovery refused")?;
            let changed = validate_prior(previous, &current, &document, &current.members)?;
            // Refresh live unit/membership and recheck without exposing a listener.
            let second = probe(prior_pid)?;
            ensure!(
                current.owner == second.owner,
                "new service identity changed during recovery"
            );
            ensure!(
                validate_prior(previous, &second, &document, &second.members)? == changed,
                "new service identity changed during recovery"
            );
            ensure!(
                store
                    .read()?
                    .map(|b| serde_json::from_slice::<Value>(&b))
                    .transpose()?
                    .as_ref()
                    == Some(&document),
                "Store changed during startup recovery"
            );
            let mut recovered = crate::config::recovery_state(&serde_json::to_vec(&document)?)?;
            recovered["revision"] = json!(
                recovered["revision"]
                    .as_u64()
                    .context("revision missing")?
                    .checked_add(1)
                    .context("revision exhausted")?
            );
            recovered["runtime_active"] = json!(false);
            let written = crate::manager_runtime::wallpapers::write_boot_store(
                store,
                &mut recovered,
                &crate::manager_runtime::wallpapers::WallpaperKeys::default(),
                None,
                |store, recovered| {
                    if changed.is_empty() {
                        // Publish both adjacent Store states and the exact replay checkpoint
                        // before clearing the dirty marker. A death before/after either atomic
                        // replacement cannot turn the saved disabled member into fresh intent.
                        let mut reservation = Epoch {
                            record: json!({"version":SCHEMA,"coverage":COVERAGE,"owner":second.owner,"stores":[document,recovered],"recovered_previous":true,"startup_replay_revision":recovered["revision"],"unsupported_reason":null}),
                            blocked: false,
                            startup_intent_held: false,
                            recovered_store: Some(recovered.clone()),
                            startup_attempted: false,
                        };
                        reservation.write(store)?;
                    }
                    Ok(())
                },
            )?;
            match written.durability {
                Durability::Durable => {}
                Durability::VisibleNotSynced(reason) => {
                    bail!("startup recovery visible but durability unconfirmed: {reason}")
                }
            }
            if !changed.is_empty() {
                // Updated in place (decision `packaging/dead-epoch-file-change-not-recovery`): the package replaced the
                // engine, launcher or unit under the old manager, and the census
                // proved the old epoch extinct. Nothing of it is left to adopt:
                // the epoch closes clean and this manager starts from the saved
                // intent (desired + enabled) the way a fresh boot does (705, 707),
                // through the clean-start decision. A death before the epoch
                // write below leaves this clean Store, which starts the same way.
                eprintln!(
                    "manager: engine updated in place ({} changed); the prior service epoch is extinct and closed clean, starting from the saved intent",
                    changed.join(", ")
                );
                updated = Some(changed);
            }
            Ok(second)
        })();
        let current = recovery.with_context(|| {
            format!(
                "the previous manager did not stop cleanly and automatic recovery failed. \
                 To recover, reboot or, after making sure no wallarium processes remain, \
                 delete {} and start the service again",
                directory.join(BOOT_STORE_FILE).display()
            )
        })?;
        Some(current)
    } else {
        match current {
            Ok(current) => Some(current),
            Err(error) => {
                unsupported_reason = Some(bounded(&error));
                None
            }
        }
    };
    // An in-place update closed the prior epoch clean: nothing was recovered.
    let recovered = recovering && updated.is_none();
    let stores = store
        .read()?
        .map(|bytes| serde_json::from_slice::<Value>(&bytes))
        .transpose()?
        .unwrap_or(Value::Null);
    let mut epoch = Epoch {
        record: json!({"version":SCHEMA,"coverage":if current.is_some(){COVERAGE}else{"unsupported-service"},"owner":current.as_ref().map(|context|&context.owner),"stores":[stores],"recovered_previous":recovered,"updated_in_place":updated,"startup_replay_revision":if recovered {stores["revision"].as_u64()} else {None},"unsupported_reason":unsupported_reason}),
        blocked: false,
        startup_intent_held: false,
        recovered_store: recovered.then_some(stores),
        startup_attempted: false,
    };
    // Also invalidate a stale eligible epoch on every unsupported clean startup.
    epoch.write(store)?;
    Ok(epoch)
}

/// Injected owner facts for tests; never a kernel or systemd observation.
#[cfg(all(test, target_os = "linux"))]
impl Current {
    fn synthetic(store: &Store, directory: &Path, pid: u32) -> Self {
        Current {
            owner: json!({"boot":"01234567-89ab-cdef-0123-456789abcdef","unit":"fixture.service","invocation":format!("{pid:032x}"),"manager":{"pid":pid,"starttime":u64::from(pid)},"host":{"pid":50,"starttime":50},"cgroup":"/user.slice/user-1000.slice/user@1000.service/app.slice/fixture.service","parent":[7,11],"group":[7,1000+pid],"store":store.service_identity().expect("test Store identity"),"directory":directory,"policy":{"KillMode":"control-group","Restart":"no","ExecStart":"/fixture/launcher serve","Delegate":"yes","DelegateSubgroup":"manager"},"launcher":"/fixture/launcher","installed":{"engine":[7,22,100,10,0],"fragment_bytes":"synthetic fixed fragment","launcher_bytes":"synthetic fixed launcher"}}),
            _group: cgroup::Group::fixture(
                File::open(directory.parent().expect("test Store parent"))
                    .expect("test Store parent"),
                directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("test Store directory name"),
            )
            .expect("test Store directory"),
            members: BTreeMap::from([(pid, (50, u64::from(pid)))]),
            prior_pid_absent: true,
            unit: BTreeMap::from([("ControlPID".into(), "0".into())]),
        }
    }

    fn synthetic_undelegated(store: &Store, directory: &Path, pid: u32) -> Self {
        let mut current = Self::synthetic(store, directory, pid);
        current.owner["policy"]["Delegate"] = json!("no");
        current.owner["policy"]["DelegateSubgroup"] = json!("");
        current
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Epoch {
    pub(crate) fn test_undelegated_bootstrap(store: &Store, directory: &Path) -> Result<Self> {
        bootstrap_with(store, directory, |_| {
            Ok(Current::synthetic_undelegated(store, directory, 100))
        })
    }
}
/// Supported delegated epoch from synthetic owner facts, for manager-level
/// tests that need Store coverage (`prepare_store`) without a real unit.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn synthetic_bootstrap(store: &Store, directory: &Path, pid: u32) -> Result<Epoch> {
    bootstrap_with(store, directory, |_| {
        Ok(Current::synthetic(store, directory, pid))
    })
}

#[cfg(test)]
#[path = "../tests/manager/service_epoch.rs"]
mod tests;
